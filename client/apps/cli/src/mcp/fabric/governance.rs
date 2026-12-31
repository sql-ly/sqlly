//! Governance tools: item access, labels and domains, error explanation and
//! SQL audit. All read-only.

use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::Deserialize;
use sqlly_fabric::ItemType;
use sqlly_fabric::export::ExportFormat;
use sqlly_fabric::governance::audit::AuditQuery;
use sqlly_fabric::governance::error_map::{ServiceError, diagnose};
use sqlly_fabric::governance::export::{
    AUDIT_CAVEAT, Sheet, audit_sheet, diagnosis_sheet, label_sheets, render, restriction_sheet,
    security_sheet,
};
use sqlly_fabric::governance::restrictions::RestrictionReport;
use sqlly_fabric::governance::sample as demo;
use sqlly_fabric::governance::security::item_security;
use sqlly_fabric::rest::FabricClient;
use sqlly_fabric::sample::sample_inventory;

use super::{
    ReqwestFabricTransport, TokioSleeper, block_on_live, fabric_token, missing_credentials_message,
    run_live_fabric,
};
use crate::fabric_cmd::governance::{audit_settings_sheet, find_item};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricItemAccessRequest {
    /// Workspace ID (a GUID).
    pub workspace_id: String,
    /// Item ID, or its exact name when only one item has it.
    pub item: String,
    /// Also read item permissions through the Fabric admin API. Needs a Fabric administrator (default: false).
    pub admin: Option<bool>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricLabelsRequest {
    /// Also list the tenant's domains. Needs a Fabric administrator (default: false).
    pub admin: Option<bool>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricExplainErrorRequest {
    /// The Fabric error: its JSON body, or a line with its error code or HTTP status.
    pub error: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricSqlAuditRequest {
    /// Workspace ID (a GUID).
    pub workspace_id: String,
    /// ID or exact name of a warehouse, SQL database or SQL analytics endpoint.
    pub item: String,
    /// Start of the range, RFC 3339. Defaults to 24 hours before the end.
    pub from: Option<String>,
    /// End of the range, RFC 3339. Defaults to now. At most 31 days after the start.
    pub to: Option<String>,
    /// Only records of people or apps whose name contains this.
    pub principal: Option<String>,
    /// Only records on objects whose name contains this.
    pub object: Option<String>,
    /// Only records whose permission check failed (default: false).
    pub denied_only: Option<bool>,
    /// Most records the query returns, 1 to 5000 (default: 1000).
    pub limit: Option<usize>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

fn json(sheets: &[Sheet]) -> String {
    render(sheets, ExportFormat::Json)
}

pub async fn handle_item_access(req: FabricItemAccessRequest) -> Result<String, String> {
    let admin = req.admin.unwrap_or(false);
    let now = Utc::now();
    if req.sample == Some(true) {
        let items = sample_inventory(now)
            .items
            .into_iter()
            .filter(|i| i.key.workspace_id.eq_ignore_ascii_case(&req.workspace_id))
            .collect();
        let reads = demo::sample_item_reads(&find_item(items, &req.item)?, admin, now);
        return Ok(json(&[
            security_sheet(&item_security(&reads)),
            restriction_sheet(&demo::sample_restrictions(&reads)),
        ]));
    }
    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_item_access", false));
    }
    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &token);
            let items = client
                .list_items(&req.workspace_id)
                .await
                .map_err(|e| format!("fabric_item_access failed: {e}"))?;
            let item = find_item(items.items, &req.item)?;
            let reads = client
                .load_item_reads(&item, &req.workspace_id, admin, now)
                .await;
            let mut restrictions = RestrictionReport::default();
            restrictions.add_onelake(&reads);
            restrictions.add_sql_not_read(&reads);
            Ok(json(&[
                security_sheet(&item_security(&reads)),
                restriction_sheet(&restrictions),
            ]))
        })
    })
    .await
}

pub async fn handle_labels(req: FabricLabelsRequest) -> Result<String, String> {
    let admin = req.admin.unwrap_or(false);
    let now = Utc::now();
    if req.sample == Some(true) {
        return Ok(json(&label_sheets(&demo::sample_labels(now, admin))));
    }
    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_labels", false));
    }
    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &token);
            let inventory = client
                .load_inventory(now)
                .await
                .map_err(|e| format!("fabric_labels failed: {e}"))?;
            Ok(json(&label_sheets(
                &client.load_labels(&inventory, admin, now).await,
            )))
        })
    })
    .await
}

/// Works on the text alone: nothing is sent anywhere.
pub async fn handle_explain_error(req: FabricExplainErrorRequest) -> Result<String, String> {
    let error = ServiceError::parse(&req.error)
        .ok_or("the text holds no Fabric error code and no HTTP status")?;
    Ok(json(&[diagnosis_sheet(&error, &diagnose(&error, None))]))
}

fn time(text: Option<&str>, name: &str) -> Result<Option<DateTime<Utc>>, String> {
    text.map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| {
            DateTime::parse_from_rfc3339(t)
                .map(|t| t.with_timezone(&Utc))
                .map_err(|_| format!("`{name}` must be a time such as 2026-05-01T08:00:00Z"))
        })
        .transpose()
}

pub async fn handle_sql_audit(req: FabricSqlAuditRequest) -> Result<String, String> {
    let now = Utc::now();
    if req.sample == Some(true) {
        return Ok(json(&[
            audit_settings_sheet(&demo::sample_audit_settings()),
            audit_sheet(&demo::sample_audit(now), true),
        ]));
    }
    let to = time(req.to.as_deref(), "to")?.unwrap_or(now);
    let from = time(req.from.as_deref(), "from")?.unwrap_or(to - Duration::hours(24));
    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_sql_audit", false));
    }
    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &token);
            let items = client
                .list_items(&req.workspace_id)
                .await
                .map_err(|e| format!("fabric_sql_audit failed: {e}"))?;
            let item = find_item(items.items, &req.item)?;
            if matches!(
                item.item_type,
                ItemType::Lakehouse | ItemType::MirroredDatabase
            ) {
                return Err(
                    "its audit log belongs to the SQL analytics endpoint; pass that item's ID"
                        .to_string(),
                );
            }
            let sql = AuditQuery {
                workspace_id: item.key.workspace_id.clone(),
                item_id: item.key.item_id.clone(),
                from,
                to,
                principal: req.principal.unwrap_or_default(),
                object: req.object.unwrap_or_default(),
                statement: String::new(),
                denied_only: req.denied_only.unwrap_or(false),
                limit: req.limit.unwrap_or(1000),
            }
            .sql()
            .map_err(|e| e.to_string())?;
            let settings = client
                .audit_settings(&item.key.workspace_id, &item.key.item_id, &item.item_type)
                .await
                .map_or_else(
                    |e| Sheet {
                        title: "SQL audit settings".to_string(),
                        columns: Vec::new(),
                        rows: Vec::new(),
                        notes: vec![format!("The settings could not be read: {}", e.error)],
                    },
                    |s| audit_settings_sheet(&s),
                );
            Ok(json(&[
                settings,
                Sheet {
                    title: "Query to run on the item's SQL connection".to_string(),
                    columns: vec!["sql"],
                    rows: vec![vec![sql]],
                    notes: vec![AUDIT_CAVEAT.to_string()],
                },
            ]))
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sample_access_reports_what_was_not_read() {
        let item = sample_inventory(Utc::now()).items.remove(0);
        let text = handle_item_access(FabricItemAccessRequest {
            workspace_id: item.key.workspace_id,
            item: item.key.item_id,
            admin: None,
            sample: Some(true),
        })
        .await
        .unwrap();
        assert!(text.contains("Access may be wider than shown."));
    }

    #[tokio::test]
    async fn explain_error_answers_without_a_token() {
        let text = handle_explain_error(FabricExplainErrorRequest {
            error: r#"{"errorCode":"InsufficientScopes"}"#.into(),
        })
        .await
        .unwrap();
        assert!(text.contains("scope"));
    }

    #[test]
    fn times_must_be_rfc3339() {
        assert!(time(Some("yesterday"), "from").is_err());
        assert_eq!(time(Some(" "), "from"), Ok(None));
    }
}
