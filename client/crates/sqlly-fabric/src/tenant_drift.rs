//! Scheduled CI tenant-drift snapshots and diff formatters for Microsoft Fabric.
//!
//! Captures a compact, versioned JSON baseline of a Fabric tenant's workspaces,
//! items, shortcuts, cross-environment references, Direct Lake guardrail
//! breaches, and SQL endpoint schema drift, then diffs a current snapshot
//! against the baseline to produce GitHub PR Markdown, Slack Block Kit JSON,
//! Microsoft Teams Adaptive Card JSON, and machine-readable JSON reports.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::export::md_cell;

/// Current JSON schema version for [`TenantBaselineSnapshot`].
pub const TENANT_BASELINE_SCHEMA_VERSION: u32 = 1;

/// Workspace metadata captured in a tenant baseline snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineWorkspace {
    pub id: String,
    pub name: String,
    pub capacity_id: Option<String>,
    pub stage: Option<String>,
}

/// Item metadata and optional definition hash captured in a baseline snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineItem {
    pub workspace_id: String,
    pub item_id: String,
    pub display_name: String,
    pub item_type: String,
    pub definition_hash: Option<String>,
}

/// OneLake shortcut captured in a baseline snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineShortcut {
    pub workspace_id: String,
    pub item_id: String,
    pub name: String,
    pub path: String,
    pub target: String,
}

/// Versioned, JSON-serializable snapshot of a Fabric tenant for CI drift checks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantBaselineSnapshot {
    pub schema_version: u32,
    pub captured_at: String,
    pub tenant_label: String,
    pub workspaces: Vec<BaselineWorkspace>,
    pub items: Vec<BaselineItem>,
    pub shortcuts: Vec<BaselineShortcut>,
    pub dev_refs_in_prod: Vec<String>,
    pub direct_lake_over_guardrails: Vec<String>,
    pub schema_drift_tables: Vec<String>,
}

impl TenantBaselineSnapshot {
    /// Serialize this baseline snapshot as pretty-printed JSON.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Deserialize a baseline snapshot from JSON.
    pub fn from_json(raw: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(raw)
    }
}

/// Recorded change to an existing workspace between baseline and current.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceChange {
    pub id: String,
    pub name_before: String,
    pub name_after: String,
    pub capacity_before: Option<String>,
    pub capacity_after: Option<String>,
    pub stage_before: Option<String>,
    pub stage_after: Option<String>,
}

/// Recorded change to an existing item between baseline and current.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemChangeRecord {
    pub workspace_id: String,
    pub item_id: String,
    pub display_name_before: String,
    pub display_name_after: String,
    pub item_type_before: String,
    pub item_type_after: String,
    pub definition_hash_before: Option<String>,
    pub definition_hash_after: Option<String>,
}

/// Recorded change to an existing shortcut's target between baseline and current.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutChange {
    pub workspace_id: String,
    pub item_id: String,
    pub name: String,
    pub path: String,
    pub target_before: String,
    pub target_after: String,
}

/// Full diff report between a baseline and current [`TenantBaselineSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantDriftReport {
    pub tenant_label: String,
    pub baseline_captured_at: String,
    pub current_captured_at: String,
    pub has_drift: bool,
    pub has_regressions: bool,
    pub headline: String,
    pub workspaces_added: Vec<BaselineWorkspace>,
    pub workspaces_removed: Vec<BaselineWorkspace>,
    pub workspaces_changed: Vec<WorkspaceChange>,
    pub items_added: Vec<BaselineItem>,
    pub items_removed: Vec<BaselineItem>,
    pub items_changed: Vec<ItemChangeRecord>,
    pub shortcuts_added: Vec<BaselineShortcut>,
    pub shortcuts_removed: Vec<BaselineShortcut>,
    pub shortcuts_changed: Vec<ShortcutChange>,
    pub new_dev_refs_in_prod: Vec<String>,
    pub resolved_dev_refs_in_prod: Vec<String>,
    pub total_dev_refs_in_prod: usize,
    pub new_direct_lake_breaches: Vec<String>,
    pub resolved_direct_lake_breaches: Vec<String>,
    pub total_direct_lake_breaches: usize,
    pub new_schema_drift_tables: Vec<String>,
    pub resolved_schema_drift_tables: Vec<String>,
    pub total_schema_drift_tables: usize,
}

/// Compute a structured drift report comparing `baseline` to `current`.
pub fn diff_tenant_snapshots(
    baseline: &TenantBaselineSnapshot,
    current: &TenantBaselineSnapshot,
) -> TenantDriftReport {
    // 1. Workspaces keyed by id.
    let base_ws: BTreeMap<&str, &BaselineWorkspace> = baseline
        .workspaces
        .iter()
        .map(|w| (w.id.as_str(), w))
        .collect();
    let curr_ws: BTreeMap<&str, &BaselineWorkspace> = current
        .workspaces
        .iter()
        .map(|w| (w.id.as_str(), w))
        .collect();

    let mut workspaces_added = Vec::new();
    let mut workspaces_removed = Vec::new();
    let mut workspaces_changed = Vec::new();

    for (id, w) in &curr_ws {
        match base_ws.get(id) {
            None => workspaces_added.push((*w).clone()),
            Some(old) => {
                if old.name != w.name || old.capacity_id != w.capacity_id || old.stage != w.stage {
                    workspaces_changed.push(WorkspaceChange {
                        id: (*id).to_string(),
                        name_before: old.name.clone(),
                        name_after: w.name.clone(),
                        capacity_before: old.capacity_id.clone(),
                        capacity_after: w.capacity_id.clone(),
                        stage_before: old.stage.clone(),
                        stage_after: w.stage.clone(),
                    });
                }
            }
        }
    }
    for (id, w) in &base_ws {
        if !curr_ws.contains_key(id) {
            workspaces_removed.push((*w).clone());
        }
    }

    // 2. Items keyed by (workspace_id, item_id).
    let base_items: BTreeMap<(&str, &str), &BaselineItem> = baseline
        .items
        .iter()
        .map(|i| ((i.workspace_id.as_str(), i.item_id.as_str()), i))
        .collect();
    let curr_items: BTreeMap<(&str, &str), &BaselineItem> = current
        .items
        .iter()
        .map(|i| ((i.workspace_id.as_str(), i.item_id.as_str()), i))
        .collect();

    let mut items_added = Vec::new();
    let mut items_removed = Vec::new();
    let mut items_changed = Vec::new();

    for (key, item) in &curr_items {
        match base_items.get(key) {
            None => items_added.push((*item).clone()),
            Some(old) => {
                if old.display_name != item.display_name
                    || old.item_type != item.item_type
                    || old.definition_hash != item.definition_hash
                {
                    items_changed.push(ItemChangeRecord {
                        workspace_id: item.workspace_id.clone(),
                        item_id: item.item_id.clone(),
                        display_name_before: old.display_name.clone(),
                        display_name_after: item.display_name.clone(),
                        item_type_before: old.item_type.clone(),
                        item_type_after: item.item_type.clone(),
                        definition_hash_before: old.definition_hash.clone(),
                        definition_hash_after: item.definition_hash.clone(),
                    });
                }
            }
        }
    }
    for (key, item) in &base_items {
        if !curr_items.contains_key(key) {
            items_removed.push((*item).clone());
        }
    }

    // 3. Shortcuts keyed by (workspace_id, item_id, path, name).
    let base_sc: BTreeMap<(&str, &str, &str, &str), &BaselineShortcut> = baseline
        .shortcuts
        .iter()
        .map(|s| {
            (
                (
                    s.workspace_id.as_str(),
                    s.item_id.as_str(),
                    s.path.as_str(),
                    s.name.as_str(),
                ),
                s,
            )
        })
        .collect();
    let curr_sc: BTreeMap<(&str, &str, &str, &str), &BaselineShortcut> = current
        .shortcuts
        .iter()
        .map(|s| {
            (
                (
                    s.workspace_id.as_str(),
                    s.item_id.as_str(),
                    s.path.as_str(),
                    s.name.as_str(),
                ),
                s,
            )
        })
        .collect();

    let mut shortcuts_added = Vec::new();
    let mut shortcuts_removed = Vec::new();
    let mut shortcuts_changed = Vec::new();

    for (key, sc) in &curr_sc {
        match base_sc.get(key) {
            None => shortcuts_added.push((*sc).clone()),
            Some(old) => {
                if old.target != sc.target {
                    shortcuts_changed.push(ShortcutChange {
                        workspace_id: sc.workspace_id.clone(),
                        item_id: sc.item_id.clone(),
                        name: sc.name.clone(),
                        path: sc.path.clone(),
                        target_before: old.target.clone(),
                        target_after: sc.target.clone(),
                    });
                }
            }
        }
    }
    for (key, sc) in &base_sc {
        if !curr_sc.contains_key(key) {
            shortcuts_removed.push((*sc).clone());
        }
    }

    // 4. Risk / guardrail string sets.
    let (new_dev_refs_in_prod, resolved_dev_refs_in_prod, total_dev_refs_in_prod) =
        diff_string_sets(&baseline.dev_refs_in_prod, &current.dev_refs_in_prod);
    let (new_direct_lake_breaches, resolved_direct_lake_breaches, total_direct_lake_breaches) =
        diff_string_sets(
            &baseline.direct_lake_over_guardrails,
            &current.direct_lake_over_guardrails,
        );
    let (new_schema_drift_tables, resolved_schema_drift_tables, total_schema_drift_tables) =
        diff_string_sets(&baseline.schema_drift_tables, &current.schema_drift_tables);

    let has_drift = !workspaces_added.is_empty()
        || !workspaces_removed.is_empty()
        || !workspaces_changed.is_empty()
        || !items_added.is_empty()
        || !items_removed.is_empty()
        || !items_changed.is_empty()
        || !shortcuts_added.is_empty()
        || !shortcuts_removed.is_empty()
        || !shortcuts_changed.is_empty()
        || !new_dev_refs_in_prod.is_empty()
        || !resolved_dev_refs_in_prod.is_empty()
        || !new_direct_lake_breaches.is_empty()
        || !resolved_direct_lake_breaches.is_empty()
        || !new_schema_drift_tables.is_empty()
        || !resolved_schema_drift_tables.is_empty();

    let has_regressions = !new_dev_refs_in_prod.is_empty()
        || !new_direct_lake_breaches.is_empty()
        || !new_schema_drift_tables.is_empty();

    let headline = build_headline(
        &workspaces_added,
        &workspaces_removed,
        &workspaces_changed,
        &items_added,
        &items_removed,
        &items_changed,
        &shortcuts_added,
        &shortcuts_removed,
        &shortcuts_changed,
        &new_dev_refs_in_prod,
        &new_direct_lake_breaches,
        &new_schema_drift_tables,
        &resolved_dev_refs_in_prod,
        &resolved_direct_lake_breaches,
        &resolved_schema_drift_tables,
    );

    TenantDriftReport {
        tenant_label: current.tenant_label.clone(),
        baseline_captured_at: baseline.captured_at.clone(),
        current_captured_at: current.captured_at.clone(),
        has_drift,
        has_regressions,
        headline,
        workspaces_added,
        workspaces_removed,
        workspaces_changed,
        items_added,
        items_removed,
        items_changed,
        shortcuts_added,
        shortcuts_removed,
        shortcuts_changed,
        new_dev_refs_in_prod,
        resolved_dev_refs_in_prod,
        total_dev_refs_in_prod,
        new_direct_lake_breaches,
        resolved_direct_lake_breaches,
        total_direct_lake_breaches,
        new_schema_drift_tables,
        resolved_schema_drift_tables,
        total_schema_drift_tables,
    }
}

fn diff_string_sets(before: &[String], after: &[String]) -> (Vec<String>, Vec<String>, usize) {
    let base_set: BTreeSet<&str> = before.iter().map(String::as_str).collect();
    let curr_set: BTreeSet<&str> = after.iter().map(String::as_str).collect();

    let added: Vec<String> = curr_set
        .difference(&base_set)
        .map(|s| (*s).to_string())
        .collect();
    let resolved: Vec<String> = base_set
        .difference(&curr_set)
        .map(|s| (*s).to_string())
        .collect();
    (added, resolved, curr_set.len())
}

fn plural(count: usize, singular: &str, plural_word: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural_word}")
    }
}

#[allow(clippy::too_many_arguments)]
fn build_headline(
    ws_added: &[BaselineWorkspace],
    ws_removed: &[BaselineWorkspace],
    ws_changed: &[WorkspaceChange],
    items_added: &[BaselineItem],
    items_removed: &[BaselineItem],
    items_changed: &[ItemChangeRecord],
    sc_added: &[BaselineShortcut],
    sc_removed: &[BaselineShortcut],
    sc_changed: &[ShortcutChange],
    new_dev_refs: &[String],
    new_dl: &[String],
    new_schema: &[String],
    resolved_dev_refs: &[String],
    resolved_dl: &[String],
    resolved_schema: &[String],
) -> String {
    let mut parts = Vec::new();
    if !sc_added.is_empty() {
        parts.push(plural(sc_added.len(), "new shortcut", "new shortcuts"));
    }
    if !sc_removed.is_empty() {
        parts.push(plural(
            sc_removed.len(),
            "removed shortcut",
            "removed shortcuts",
        ));
    }
    if !sc_changed.is_empty() {
        parts.push(plural(
            sc_changed.len(),
            "changed shortcut",
            "changed shortcuts",
        ));
    }
    if !new_dev_refs.is_empty() {
        parts.push(plural(
            new_dev_refs.len(),
            "Dev ref in Prod",
            "Dev refs in Prod",
        ));
    }
    if !new_dl.is_empty() {
        parts.push(plural(
            new_dl.len(),
            "table over Direct Lake guardrails",
            "tables over Direct Lake guardrails",
        ));
    }
    if !new_schema.is_empty() {
        parts.push(plural(
            new_schema.len(),
            "schema drift table",
            "schema drift tables",
        ));
    }
    if !ws_added.is_empty() {
        parts.push(plural(ws_added.len(), "new workspace", "new workspaces"));
    }
    if !ws_removed.is_empty() {
        parts.push(plural(
            ws_removed.len(),
            "removed workspace",
            "removed workspaces",
        ));
    }
    if !ws_changed.is_empty() {
        parts.push(plural(
            ws_changed.len(),
            "changed workspace",
            "changed workspaces",
        ));
    }
    if !items_added.is_empty() {
        parts.push(plural(items_added.len(), "new item", "new items"));
    }
    if !items_removed.is_empty() {
        parts.push(plural(items_removed.len(), "removed item", "removed items"));
    }
    if !items_changed.is_empty() {
        parts.push(plural(items_changed.len(), "changed item", "changed items"));
    }
    let resolved_total = resolved_dev_refs.len() + resolved_dl.len() + resolved_schema.len();
    if resolved_total > 0 {
        parts.push(plural(resolved_total, "resolved issue", "resolved issues"));
    }

    if parts.is_empty() {
        "No tenant drift detected".to_string()
    } else {
        parts.join(", ")
    }
}

/// Format a [`TenantDriftReport`] as GitHub PR-ready Markdown with status badges and tables.
pub fn tenant_drift_to_markdown(report: &TenantDriftReport) -> String {
    let status_badge = if report.has_regressions {
        "![Regressions](https://img.shields.io/badge/Fabric_Drift-Regressions_Detected-red)"
    } else if report.has_drift {
        "![Drift](https://img.shields.io/badge/Fabric_Drift-Changes_Detected-yellow)"
    } else {
        "![Clean](https://img.shields.io/badge/Fabric_Drift-Clean-brightgreen)"
    };

    let mut out = format!(
        "# Fabric Tenant Drift Report — {}\n\n{}\n\n**Summary:** {}\n\nBaseline: `{}` → Current: `{}`\n\n",
        report.tenant_label,
        status_badge,
        report.headline,
        report.baseline_captured_at,
        report.current_captured_at,
    );

    out.push_str("| Surface | Added / New | Removed / Resolved | Changed |\n|---|---|---|---|\n");
    out.push_str(&format!(
        "| Workspaces | {} | {} | {} |\n",
        report.workspaces_added.len(),
        report.workspaces_removed.len(),
        report.workspaces_changed.len(),
    ));
    out.push_str(&format!(
        "| Items | {} | {} | {} |\n",
        report.items_added.len(),
        report.items_removed.len(),
        report.items_changed.len(),
    ));
    out.push_str(&format!(
        "| Shortcuts | {} | {} | {} |\n",
        report.shortcuts_added.len(),
        report.shortcuts_removed.len(),
        report.shortcuts_changed.len(),
    ));
    out.push_str(&format!(
        "| Dev refs in Prod | {} | {} | — |\n",
        report.new_dev_refs_in_prod.len(),
        report.resolved_dev_refs_in_prod.len(),
    ));
    out.push_str(&format!(
        "| Direct Lake guardrail breaches | {} | {} | — |\n",
        report.new_direct_lake_breaches.len(),
        report.resolved_direct_lake_breaches.len(),
    ));
    out.push_str(&format!(
        "| Schema drift tables | {} | {} | — |\n\n",
        report.new_schema_drift_tables.len(),
        report.resolved_schema_drift_tables.len(),
    ));

    if !report.new_dev_refs_in_prod.is_empty() {
        out.push_str("## New Dev References in Prod\n\n");
        for r in &report.new_dev_refs_in_prod {
            out.push_str(&format!("- `{}`\n", r));
        }
        out.push('\n');
    }

    if !report.new_direct_lake_breaches.is_empty() {
        out.push_str("## New Direct Lake Guardrail Breaches\n\n");
        for b in &report.new_direct_lake_breaches {
            out.push_str(&format!("- `{}`\n", b));
        }
        out.push('\n');
    }

    if !report.new_schema_drift_tables.is_empty() {
        out.push_str("## New Schema Drift Tables\n\n");
        for t in &report.new_schema_drift_tables {
            out.push_str(&format!("- `{}`\n", t));
        }
        out.push('\n');
    }

    if !report.shortcuts_added.is_empty()
        || !report.shortcuts_removed.is_empty()
        || !report.shortcuts_changed.is_empty()
    {
        out.push_str("## Shortcut Changes\n\n| Action | Workspace | Name | Path | Target |\n|---|---|---|---|---|\n");
        for s in &report.shortcuts_added {
            out.push_str(&format!(
                "| Added | {} | {} | {} | {} |\n",
                md_cell(&s.workspace_id),
                md_cell(&s.name),
                md_cell(&s.path),
                md_cell(&s.target),
            ));
        }
        for s in &report.shortcuts_removed {
            out.push_str(&format!(
                "| Removed | {} | {} | {} | {} |\n",
                md_cell(&s.workspace_id),
                md_cell(&s.name),
                md_cell(&s.path),
                md_cell(&s.target),
            ));
        }
        for s in &report.shortcuts_changed {
            out.push_str(&format!(
                "| Changed | {} | {} | {} | {} → {} |\n",
                md_cell(&s.workspace_id),
                md_cell(&s.name),
                md_cell(&s.path),
                md_cell(&s.target_before),
                md_cell(&s.target_after),
            ));
        }
        out.push('\n');
    }

    if !report.items_added.is_empty()
        || !report.items_removed.is_empty()
        || !report.items_changed.is_empty()
    {
        out.push_str(
            "## Item Changes\n\n| Action | Workspace | Item | Type |\n|---|---|---|---|\n",
        );
        for i in &report.items_added {
            out.push_str(&format!(
                "| Added | {} | {} | {} |\n",
                md_cell(&i.workspace_id),
                md_cell(&i.display_name),
                md_cell(&i.item_type),
            ));
        }
        for i in &report.items_removed {
            out.push_str(&format!(
                "| Removed | {} | {} | {} |\n",
                md_cell(&i.workspace_id),
                md_cell(&i.display_name),
                md_cell(&i.item_type),
            ));
        }
        for i in &report.items_changed {
            out.push_str(&format!(
                "| Changed | {} | {} | {} |\n",
                md_cell(&i.workspace_id),
                md_cell(&i.display_name_after),
                md_cell(&i.item_type_after),
            ));
        }
        out.push('\n');
    }

    out
}

/// Format a [`TenantDriftReport`] as a Slack Block Kit JSON payload.
pub fn tenant_drift_to_slack_json(report: &TenantDriftReport) -> String {
    let status_text = if report.has_regressions {
        "Regressions detected"
    } else if report.has_drift {
        "Drift detected"
    } else {
        "Clean — no drift"
    };

    let mut blocks = vec![
        json!({
            "type": "header",
            "text": {
                "type": "plain_text",
                "text": format!("Fabric Tenant Drift: {}", report.tenant_label),
                "emoji": true
            }
        }),
        json!({
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": format!("*Status:* {}\n*Summary:* {}", status_text, report.headline)
            }
        }),
        json!({
            "type": "section",
            "fields": [
                {
                    "type": "mrkdwn",
                    "text": format!("*Workspaces*\n+{} / -{} / ~{}", report.workspaces_added.len(), report.workspaces_removed.len(), report.workspaces_changed.len())
                },
                {
                    "type": "mrkdwn",
                    "text": format!("*Items*\n+{} / -{} / ~{}", report.items_added.len(), report.items_removed.len(), report.items_changed.len())
                },
                {
                    "type": "mrkdwn",
                    "text": format!("*Shortcuts*\n+{} / -{} / ~{}", report.shortcuts_added.len(), report.shortcuts_removed.len(), report.shortcuts_changed.len())
                },
                {
                    "type": "mrkdwn",
                    "text": format!("*Regressions*\n{} Dev refs, {} DL breaches, {} schema drift", report.new_dev_refs_in_prod.len(), report.new_direct_lake_breaches.len(), report.new_schema_drift_tables.len())
                }
            ]
        }),
    ];

    if report.has_regressions {
        let mut lines = Vec::new();
        for r in &report.new_dev_refs_in_prod {
            lines.push(format!("• *Dev ref in Prod:* `{r}`"));
        }
        for b in &report.new_direct_lake_breaches {
            lines.push(format!("• *Direct Lake guardrail:* `{b}`"));
        }
        for t in &report.new_schema_drift_tables {
            lines.push(format!("• *Schema drift:* `{t}`"));
        }
        blocks.push(json!({
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": lines.join("\n")
            }
        }));
    }

    blocks.push(json!({
        "type": "context",
        "elements": [
            {
                "type": "mrkdwn",
                "text": format!("Baseline `{}` → Current `{}`", report.baseline_captured_at, report.current_captured_at)
            }
        ]
    }));

    serde_json::to_string_pretty(&json!({ "blocks": blocks }))
        .unwrap_or_else(|_| "{\"blocks\":[]}".to_string())
}

/// Format a [`TenantDriftReport`] as a Microsoft Teams Adaptive Card JSON payload.
pub fn tenant_drift_to_teams_json(report: &TenantDriftReport) -> String {
    let status_color = if report.has_regressions {
        "Attention"
    } else if report.has_drift {
        "Warning"
    } else {
        "Good"
    };
    let status_label = if report.has_regressions {
        "Regressions Detected"
    } else if report.has_drift {
        "Changes Detected"
    } else {
        "Clean"
    };

    let mut body = vec![
        json!({
            "type": "TextBlock",
            "size": "Large",
            "weight": "Bolder",
            "text": format!("Fabric Tenant Drift — {}", report.tenant_label)
        }),
        json!({
            "type": "TextBlock",
            "color": status_color,
            "weight": "Bolder",
            "text": format!("{}: {}", status_label, report.headline),
            "wrap": true
        }),
        json!({
            "type": "FactSet",
            "facts": [
                { "title": "Baseline", "value": report.baseline_captured_at },
                { "title": "Current", "value": report.current_captured_at },
                { "title": "Workspaces (+/-/~)", "value": format!("+{} / -{} / ~{}", report.workspaces_added.len(), report.workspaces_removed.len(), report.workspaces_changed.len()) },
                { "title": "Items (+/-/~)", "value": format!("+{} / -{} / ~{}", report.items_added.len(), report.items_removed.len(), report.items_changed.len()) },
                { "title": "Shortcuts (+/-/~)", "value": format!("+{} / -{} / ~{}", report.shortcuts_added.len(), report.shortcuts_removed.len(), report.shortcuts_changed.len()) },
                { "title": "New Dev refs in Prod", "value": report.new_dev_refs_in_prod.len().to_string() },
                { "title": "New Direct Lake breaches", "value": report.new_direct_lake_breaches.len().to_string() },
                { "title": "New schema drift tables", "value": report.new_schema_drift_tables.len().to_string() }
            ]
        }),
    ];

    if report.has_regressions {
        let mut details = Vec::new();
        for r in &report.new_dev_refs_in_prod {
            details.push(format!("- Dev ref in Prod: {r}"));
        }
        for b in &report.new_direct_lake_breaches {
            details.push(format!("- Direct Lake guardrail: {b}"));
        }
        for t in &report.new_schema_drift_tables {
            details.push(format!("- Schema drift: {t}"));
        }
        body.push(json!({
            "type": "TextBlock",
            "text": details.join("\n"),
            "wrap": true
        }));
    }

    let card = json!({
        "type": "AdaptiveCard",
        "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
        "version": "1.4",
        "body": body
    });

    serde_json::to_string_pretty(&card).unwrap_or_else(|_| "{}".to_string())
}

/// Format a [`TenantDriftReport`] as pretty-printed JSON.
pub fn tenant_drift_to_json(report: &TenantDriftReport) -> String {
    serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_string())
}

/// Build a synthetic `(baseline, current)` snapshot pair for demos and tests.
pub fn sample_tenant_baselines() -> (TenantBaselineSnapshot, TenantBaselineSnapshot) {
    let baseline = TenantBaselineSnapshot {
        schema_version: TENANT_BASELINE_SCHEMA_VERSION,
        captured_at: "2026-12-19T06:00:00Z".into(),
        tenant_label: "Contoso-Fabric-Prod".into(),
        workspaces: vec![
            BaselineWorkspace {
                id: "ws-prod-retail".into(),
                name: "Retail-Analytics-Prod".into(),
                capacity_id: Some("cap-f64-eastus".into()),
                stage: Some("Prod".into()),
            },
            BaselineWorkspace {
                id: "ws-prod-finance".into(),
                name: "Finance-Prod".into(),
                capacity_id: Some("cap-f64-eastus".into()),
                stage: Some("Prod".into()),
            },
        ],
        items: vec![
            BaselineItem {
                workspace_id: "ws-prod-retail".into(),
                item_id: "lh-gold".into(),
                display_name: "Retail-Gold-Lakehouse".into(),
                item_type: "Lakehouse".into(),
                definition_hash: Some("sha256:aaa111".into()),
            },
            BaselineItem {
                workspace_id: "ws-prod-retail".into(),
                item_id: "sm-exec".into(),
                display_name: "Executive-Sales-Model".into(),
                item_type: "SemanticModel".into(),
                definition_hash: Some("sha256:bbb222".into()),
            },
        ],
        shortcuts: vec![BaselineShortcut {
            workspace_id: "ws-prod-retail".into(),
            item_id: "lh-gold".into(),
            name: "ext_orders".into(),
            path: "/Tables".into(),
            target: "abfss://curated@contoso.dfs.core.windows.net/orders".into(),
        }],
        dev_refs_in_prod: Vec::new(),
        direct_lake_over_guardrails: vec!["Executive-Sales-Model.fact_legacy".into()],
        schema_drift_tables: Vec::new(),
    };

    let current = TenantBaselineSnapshot {
        schema_version: TENANT_BASELINE_SCHEMA_VERSION,
        captured_at: "2026-12-20T06:00:00Z".into(),
        tenant_label: "Contoso-Fabric-Prod".into(),
        workspaces: vec![
            BaselineWorkspace {
                id: "ws-prod-retail".into(),
                name: "Retail-Analytics-Prod".into(),
                capacity_id: Some("cap-f64-eastus".into()),
                stage: Some("Prod".into()),
            },
            BaselineWorkspace {
                id: "ws-prod-finance".into(),
                name: "Finance-Prod".into(),
                capacity_id: Some("cap-f32-eastus".into()),
                stage: Some("Prod".into()),
            },
        ],
        items: vec![
            BaselineItem {
                workspace_id: "ws-prod-retail".into(),
                item_id: "lh-gold".into(),
                display_name: "Retail-Gold-Lakehouse".into(),
                item_type: "Lakehouse".into(),
                definition_hash: Some("sha256:aaa111".into()),
            },
            BaselineItem {
                workspace_id: "ws-prod-retail".into(),
                item_id: "sm-exec".into(),
                display_name: "Executive-Sales-Model".into(),
                item_type: "SemanticModel".into(),
                definition_hash: Some("sha256:bbb333".into()),
            },
            BaselineItem {
                workspace_id: "ws-prod-retail".into(),
                item_id: "nb-promo".into(),
                display_name: "Promo-Attribution-Notebook".into(),
                item_type: "Notebook".into(),
                definition_hash: Some("sha256:ccc444".into()),
            },
        ],
        shortcuts: vec![
            BaselineShortcut {
                workspace_id: "ws-prod-retail".into(),
                item_id: "lh-gold".into(),
                name: "ext_orders".into(),
                path: "/Tables".into(),
                target: "abfss://curated@contoso.dfs.core.windows.net/orders".into(),
            },
            BaselineShortcut {
                workspace_id: "ws-prod-retail".into(),
                item_id: "lh-gold".into(),
                name: "ext_returns".into(),
                path: "/Tables".into(),
                target: "abfss://curated@contoso.dfs.core.windows.net/returns".into(),
            },
            BaselineShortcut {
                workspace_id: "ws-prod-retail".into(),
                item_id: "lh-gold".into(),
                name: "ext_loyalty".into(),
                path: "/Tables".into(),
                target: "abfss://curated@contoso.dfs.core.windows.net/loyalty".into(),
            },
            BaselineShortcut {
                workspace_id: "ws-prod-retail".into(),
                item_id: "lh-gold".into(),
                name: "ext_promos".into(),
                path: "/Tables".into(),
                target: "abfss://curated@contoso.dfs.core.windows.net/promos".into(),
            },
        ],
        dev_refs_in_prod: vec![
            "Promo-Attribution-Notebook -> Retail-Dev-Lakehouse".into(),
            "Executive-Sales-Model -> Dev-Staging-Warehouse".into(),
        ],
        direct_lake_over_guardrails: vec![
            "Executive-Sales-Model.fact_legacy".into(),
            "Executive-Sales-Model.fact_pos_events".into(),
            "Executive-Sales-Model.fact_clickstream".into(),
            "Executive-Sales-Model.fact_inventory_daily".into(),
            "Executive-Sales-Model.fact_promotions".into(),
        ],
        schema_drift_tables: vec!["dbo.fact_pos_events".into()],
    };

    (baseline, current)
}

/// Ready-to-display sample tenant drift report.
pub fn sample_tenant_drift_report() -> TenantDriftReport {
    let (baseline, current) = sample_tenant_baselines();
    diff_tenant_snapshots(&baseline, &current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_json_serialization() {
        let (baseline, _) = sample_tenant_baselines();
        let raw = baseline.to_json().expect("serialize");
        let parsed = TenantBaselineSnapshot::from_json(&raw).expect("deserialize");
        assert_eq!(parsed, baseline);
        assert_eq!(parsed.schema_version, TENANT_BASELINE_SCHEMA_VERSION);
    }

    #[test]
    fn zero_drift_case() {
        let (baseline, _) = sample_tenant_baselines();
        let report = diff_tenant_snapshots(&baseline, &baseline);
        assert!(!report.has_drift);
        assert!(!report.has_regressions);
        assert_eq!(report.headline, "No tenant drift detected");
        assert!(report.workspaces_added.is_empty());
        assert!(report.items_changed.is_empty());
        assert!(report.new_dev_refs_in_prod.is_empty());
    }

    #[test]
    fn regression_case_builds_headline_and_tracks_all_deltas() {
        let report = sample_tenant_drift_report();
        assert!(report.has_drift);
        assert!(report.has_regressions);
        assert_eq!(report.shortcuts_added.len(), 3);
        assert_eq!(report.new_dev_refs_in_prod.len(), 2);
        assert_eq!(report.new_direct_lake_breaches.len(), 4);
        assert_eq!(report.new_schema_drift_tables.len(), 1);
        assert_eq!(report.workspaces_changed.len(), 1);
        assert_eq!(report.items_added.len(), 1);
        assert_eq!(report.items_changed.len(), 1);

        assert!(report.headline.contains("3 new shortcuts"));
        assert!(report.headline.contains("2 Dev refs in Prod"));
        assert!(
            report
                .headline
                .contains("4 tables over Direct Lake guardrails")
        );
    }

    #[test]
    fn resolved_only_is_drift_without_regressions() {
        let (baseline, _) = sample_tenant_baselines();
        let mut improved = baseline.clone();
        improved.direct_lake_over_guardrails.clear();

        let report = diff_tenant_snapshots(&baseline, &improved);
        assert!(report.has_drift);
        assert!(!report.has_regressions);
        assert_eq!(report.resolved_direct_lake_breaches.len(), 1);
        assert!(report.headline.contains("1 resolved issue"));
    }

    #[test]
    fn formatters_emit_valid_markdown_slack_teams_and_json() {
        let report = sample_tenant_drift_report();

        let md = tenant_drift_to_markdown(&report).replace("\r\n", "\n");
        assert!(md.contains("# Fabric Tenant Drift Report"));
        assert!(md.contains("New Dev References in Prod"));
        assert!(md.contains("New Direct Lake Guardrail Breaches"));
        assert!(md.contains("Shortcut Changes"));

        let slack_raw = tenant_drift_to_slack_json(&report);
        let slack: serde_json::Value = serde_json::from_str(&slack_raw).expect("valid slack json");
        let blocks = slack
            .get("blocks")
            .and_then(|b| b.as_array())
            .expect("blocks array");
        assert!(blocks.len() >= 4);
        assert_eq!(blocks[0]["type"], "header");

        let teams_raw = tenant_drift_to_teams_json(&report);
        let teams: serde_json::Value = serde_json::from_str(&teams_raw).expect("valid teams json");
        assert_eq!(teams["type"], "AdaptiveCard");
        assert_eq!(teams["version"], "1.4");
        let body = teams
            .get("body")
            .and_then(|b| b.as_array())
            .expect("body array");
        assert!(body.len() >= 3);

        let json_raw = tenant_drift_to_json(&report);
        let round_trip: TenantDriftReport =
            serde_json::from_str(&json_raw).expect("valid report json");
        assert_eq!(round_trip, report);
    }
}
