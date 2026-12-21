//! Additive Microsoft Fabric & Power BI REST endpoint URL builders and typed
//! JSON response parsers (companion to [`crate::rest`]).

use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::rest::{ApiError, FABRIC_API_BASE, encode_path_segment};

/// Base URL for Power BI / Fabric Semantic Model REST endpoints.
pub const POWERBI_API_BASE: &str = "https://api.powerbi.com/v1.0/myorg";

fn parse_json(body: &str, label: &str) -> Result<Value, ApiError> {
    serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("{label} response is not valid JSON: {e}")))
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

fn utc_field(v: &Value, key: &str) -> Option<DateTime<Utc>> {
    v.get(key)
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

// ---------------------------------------------------------------------------
// 1. queryActivityRuns
// ---------------------------------------------------------------------------

/// Build `POST /v1/workspaces/{ws}/datapipelines/pipelineruns/{run_id}/queryActivityRuns`.
pub fn query_activity_runs_url(workspace_id: &str, run_id: &str) -> String {
    format!(
        "{FABRIC_API_BASE}/workspaces/{}/datapipelines/pipelineruns/{}/queryActivityRuns",
        encode_path_segment(workspace_id),
        encode_path_segment(run_id),
    )
}

/// Build the JSON request body for `queryActivityRuns`.
pub fn query_activity_runs_body(
    last_updated_after: DateTime<Utc>,
    last_updated_before: DateTime<Utc>,
    continuation_token: Option<&str>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "lastUpdatedAfter".into(),
        json!(last_updated_after.to_rfc3339()),
    );
    obj.insert(
        "lastUpdatedBefore".into(),
        json!(last_updated_before.to_rfc3339()),
    );
    if let Some(tok) = continuation_token.filter(|t| !t.is_empty()) {
        obj.insert("continuationToken".into(), json!(tok));
    }
    Value::Object(obj)
}

/// One pipeline activity execution returned by `queryActivityRuns`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineActivityRun {
    pub activity_run_id: String,
    pub activity_name: String,
    pub activity_type: String,
    pub status: String,
    pub start_utc: Option<DateTime<Utc>>,
    pub end_utc: Option<DateTime<Utc>>,
    pub duration_ms: Option<u64>,
    pub error_message: Option<String>,
}

/// Parsed page of `queryActivityRuns` results.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityRunsPage {
    pub runs: Vec<PipelineActivityRun>,
    pub continuation_token: Option<String>,
}

/// Parse the JSON payload returned by `queryActivityRuns`.
pub fn parse_query_activity_runs(body: &str) -> Result<ActivityRunsPage, ApiError> {
    let root = parse_json(body, "queryActivityRuns")?;
    let arr = root.get("value").and_then(Value::as_array).ok_or_else(|| {
        ApiError::InvalidResponse("queryActivityRuns response missing `value` array".into())
    })?;
    let runs = arr
        .iter()
        .map(|v| PipelineActivityRun {
            activity_run_id: str_field(v, "activityRunId").unwrap_or_default(),
            activity_name: str_field(v, "activityName").unwrap_or_default(),
            activity_type: str_field(v, "activityType").unwrap_or_default(),
            status: str_field(v, "status").unwrap_or_default(),
            start_utc: utc_field(v, "activityRunStart"),
            end_utc: utc_field(v, "activityRunEnd"),
            duration_ms: v.get("durationInMs").and_then(Value::as_u64),
            error_message: v
                .get("error")
                .and_then(|e| str_field(e, "message").or_else(|| str_field(e, "errorCode"))),
        })
        .collect();
    Ok(ActivityRunsPage {
        runs,
        continuation_token: str_field(&root, "continuationToken"),
    })
}

// ---------------------------------------------------------------------------
// 2. Semantic Model refresh history
// ---------------------------------------------------------------------------

/// Build `GET /v1.0/myorg/groups/{ws}/datasets/{model}/refreshes`.
pub fn semantic_model_refreshes_url(
    workspace_id: &str,
    model_id: &str,
    top: Option<u32>,
) -> String {
    let base = format!(
        "{POWERBI_API_BASE}/groups/{}/datasets/{}/refreshes",
        encode_path_segment(workspace_id),
        encode_path_segment(model_id),
    );
    match top {
        Some(n) => format!("{base}?$top={n}"),
        None => base,
    }
}

/// One Semantic Model refresh history entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticModelRefreshEntry {
    pub request_id: String,
    pub refresh_type: String,
    pub status: String,
    pub start_utc: Option<DateTime<Utc>>,
    pub end_utc: Option<DateTime<Utc>>,
    pub service_exception_json: Option<String>,
}

/// Parse the JSON payload from `GET .../datasets/{model}/refreshes`.
pub fn parse_semantic_model_refreshes(
    body: &str,
) -> Result<Vec<SemanticModelRefreshEntry>, ApiError> {
    let root = parse_json(body, "semanticModelRefreshes")?;
    let arr = root.get("value").and_then(Value::as_array).ok_or_else(|| {
        ApiError::InvalidResponse("semantic model refreshes missing `value` array".into())
    })?;
    Ok(arr
        .iter()
        .map(|v| SemanticModelRefreshEntry {
            request_id: str_field(v, "requestId")
                .or_else(|| v.get("id").and_then(Value::as_i64).map(|n| n.to_string()))
                .unwrap_or_default(),
            refresh_type: str_field(v, "refreshType").unwrap_or_default(),
            status: str_field(v, "status").unwrap_or_default(),
            start_utc: utc_field(v, "startTime"),
            end_utc: utc_field(v, "endTime"),
            service_exception_json: str_field(v, "serviceExceptionJson"),
        })
        .collect())
}

// ---------------------------------------------------------------------------
// 3. OneLake Data Access Roles
// ---------------------------------------------------------------------------

/// Build `GET /v1/workspaces/{ws}/items/{lakehouse}/dataAccessRoles`.
pub fn onelake_data_access_roles_url(workspace_id: &str, lakehouse_id: &str) -> String {
    format!(
        "{FABRIC_API_BASE}/workspaces/{}/items/{}/dataAccessRoles",
        encode_path_segment(workspace_id),
        encode_path_segment(lakehouse_id),
    )
}

/// One decision rule inside a OneLake Data Access Role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataAccessDecisionRule {
    pub effect: String,
    pub paths: Vec<String>,
    pub actions: Vec<String>,
}

/// One member assigned to a OneLake Data Access Role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataAccessMember {
    pub object_id: String,
    pub object_type: String,
    pub tenant_id: Option<String>,
}

/// OneLake Data Access Role parsed from `dataAccessRoles`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OneLakeDataAccessRole {
    pub id: String,
    pub name: String,
    pub decision_rules: Vec<DataAccessDecisionRule>,
    pub members: Vec<DataAccessMember>,
}

/// Parse the JSON payload from `GET .../items/{lakehouse}/dataAccessRoles`.
pub fn parse_onelake_data_access_roles(body: &str) -> Result<Vec<OneLakeDataAccessRole>, ApiError> {
    let root = parse_json(body, "dataAccessRoles")?;
    let arr = root.get("value").and_then(Value::as_array).ok_or_else(|| {
        ApiError::InvalidResponse("dataAccessRoles response missing `value` array".into())
    })?;
    let mut roles = Vec::with_capacity(arr.len());
    for v in arr {
        let mut rules = Vec::new();
        if let Some(dr_arr) = v.get("decisionRules").and_then(Value::as_array) {
            for r in dr_arr {
                let effect = str_field(r, "effect").unwrap_or_else(|| "Permit".into());
                let mut paths = Vec::new();
                let mut actions = Vec::new();
                if let Some(perms) = r.get("permission").and_then(Value::as_array) {
                    for p in perms {
                        let attr = str_field(p, "attributeName").unwrap_or_default();
                        let vals: Vec<String> = p
                            .get("attributeValueIncludedIn")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(ToString::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if attr.eq_ignore_ascii_case("Path") {
                            paths.extend(vals);
                        } else if attr.eq_ignore_ascii_case("Action") {
                            actions.extend(vals);
                        }
                    }
                }
                rules.push(DataAccessDecisionRule {
                    effect,
                    paths,
                    actions,
                });
            }
        }

        let mut members = Vec::new();
        if let Some(entra) = v
            .get("members")
            .and_then(|m| m.get("microsoftEntraMembers"))
            .and_then(Value::as_array)
        {
            for m in entra {
                members.push(DataAccessMember {
                    object_id: str_field(m, "objectId").unwrap_or_default(),
                    object_type: str_field(m, "objectType").unwrap_or_default(),
                    tenant_id: str_field(m, "tenantId"),
                });
            }
        }

        roles.push(OneLakeDataAccessRole {
            id: str_field(v, "id").unwrap_or_default(),
            name: str_field(v, "name").unwrap_or_default(),
            decision_rules: rules,
            members,
        });
    }
    Ok(roles)
}

// ---------------------------------------------------------------------------
// 4. Environment staging libraries
// ---------------------------------------------------------------------------

/// Build `GET /v1/workspaces/{ws}/environments/{env}/staging/libraries`.
pub fn environment_staging_libraries_url(workspace_id: &str, environment_id: &str) -> String {
    format!(
        "{FABRIC_API_BASE}/workspaces/{}/environments/{}/staging/libraries",
        encode_path_segment(workspace_id),
        encode_path_segment(environment_id),
    )
}

/// One library entry inside a Fabric Environment's staging libraries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentLibraryEntry {
    pub name: String,
    pub version: Option<String>,
    pub source: String,
}

/// Parsed Environment staging libraries payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentStagingLibraries {
    pub custom_libraries: Vec<EnvironmentLibraryEntry>,
    pub environment_yml: Option<String>,
}

/// Parse the JSON payload from `GET .../environments/{env}/staging/libraries`.
pub fn parse_environment_staging_libraries(
    body: &str,
) -> Result<EnvironmentStagingLibraries, ApiError> {
    let root = parse_json(body, "environmentStagingLibraries")?;
    let mut custom_libraries = Vec::new();
    if let Some(custom) = root.get("customLibraries").and_then(Value::as_object) {
        for (source, list) in custom {
            if let Some(arr) = list.as_array() {
                for item in arr {
                    if let Some(file_name) = item.as_str() {
                        custom_libraries.push(EnvironmentLibraryEntry {
                            name: file_name.to_string(),
                            version: None,
                            source: source.clone(),
                        });
                    } else if let Some(obj) = item.as_object() {
                        let name = obj
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let version = obj
                            .get("version")
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        custom_libraries.push(EnvironmentLibraryEntry {
                            name,
                            version,
                            source: source.clone(),
                        });
                    }
                }
            }
        }
    }
    let environment_yml = str_field(&root, "environmentYml");
    Ok(EnvironmentStagingLibraries {
        custom_libraries,
        environment_yml,
    })
}

// ---------------------------------------------------------------------------
// 5. Variable Library definitions
// ---------------------------------------------------------------------------

/// Build `POST /v1/workspaces/{ws}/variableLibraries/{id}/getDefinition`.
pub fn variable_library_get_definition_url(
    workspace_id: &str,
    variable_library_id: &str,
) -> String {
    format!(
        "{FABRIC_API_BASE}/workspaces/{}/variableLibraries/{}/getDefinition",
        encode_path_segment(workspace_id),
        encode_path_segment(variable_library_id),
    )
}

/// One variable entry decoded from a Fabric Variable Library definition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VariableDefinition {
    pub name: String,
    pub value_type: String,
    pub value: Value,
    pub note: Option<String>,
}

/// Decoded Variable Library definition (supports Fabric `definition.parts`
/// base64 payloads as well as inline `variables` JSON).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VariableLibraryDefinition {
    pub active_value_set: Option<String>,
    pub variables: Vec<VariableDefinition>,
}

/// Parse the JSON payload from `POST .../variableLibraries/{id}/getDefinition`.
pub fn parse_variable_library_definition(
    body: &str,
) -> Result<VariableLibraryDefinition, ApiError> {
    let root = parse_json(body, "variableLibraryDefinition")?;
    let mut variables = Vec::new();
    let mut active_value_set = str_field(&root, "activeValueSet");

    let parse_vars_array = |arr: &[Value], out: &mut Vec<VariableDefinition>| {
        for v in arr {
            out.push(VariableDefinition {
                name: str_field(v, "name").unwrap_or_default(),
                value_type: str_field(v, "type").unwrap_or_else(|| "String".into()),
                value: v.get("value").cloned().unwrap_or(Value::Null),
                note: str_field(v, "note"),
            });
        }
    };

    if let Some(arr) = root.get("variables").and_then(Value::as_array) {
        parse_vars_array(arr, &mut variables);
    }

    if let Some(parts) = root
        .get("definition")
        .and_then(|d| d.get("parts"))
        .and_then(Value::as_array)
    {
        for part in parts {
            let path = str_field(part, "path").unwrap_or_default();
            let payload_b64 = match str_field(part, "payload") {
                Some(p) => p,
                None => continue,
            };
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(payload_b64.as_bytes())
                .map_err(|e| {
                    ApiError::InvalidResponse(format!(
                        "variable library part `{path}` invalid base64: {e}"
                    ))
                })?;
            let Ok(part_json) = serde_json::from_slice::<Value>(&decoded) else {
                continue;
            };
            if active_value_set.is_none() {
                active_value_set = str_field(&part_json, "activeValueSet");
            }
            if let Some(arr) = part_json.get("variables").and_then(Value::as_array) {
                parse_vars_array(arr, &mut variables);
            }
        }
    }

    Ok(VariableLibraryDefinition {
        active_value_set,
        variables,
    })
}

// ---------------------------------------------------------------------------
// 6. Deployment Pipeline stage items
// ---------------------------------------------------------------------------

/// Build `GET /v1/deploymentPipelines/{id}/stages/{stage}/items`.
pub fn deployment_pipeline_stage_items_url(pipeline_id: &str, stage_id: &str) -> String {
    format!(
        "{FABRIC_API_BASE}/deploymentPipelines/{}/stages/{}/items",
        encode_path_segment(pipeline_id),
        encode_path_segment(stage_id),
    )
}

/// One item returned by `GET /v1/deploymentPipelines/{id}/stages/{stage}/items`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentStageItem {
    pub item_id: String,
    pub item_display_name: String,
    pub item_type: String,
    pub source_item_id: Option<String>,
    pub target_item_id: Option<String>,
    pub last_deployment_time_utc: Option<DateTime<Utc>>,
}

/// Parse the JSON payload from `GET /v1/deploymentPipelines/{id}/stages/{stage}/items`.
pub fn parse_deployment_pipeline_stage_items(
    body: &str,
) -> Result<Vec<DeploymentStageItem>, ApiError> {
    let root = parse_json(body, "deploymentStageItems")?;
    let arr = root.get("value").and_then(Value::as_array).ok_or_else(|| {
        ApiError::InvalidResponse("deployment stage items missing `value` array".into())
    })?;
    Ok(arr
        .iter()
        .map(|v| DeploymentStageItem {
            item_id: str_field(v, "itemId").unwrap_or_default(),
            item_display_name: str_field(v, "itemDisplayName").unwrap_or_default(),
            item_type: str_field(v, "itemType").unwrap_or_default(),
            source_item_id: str_field(v, "sourceItemId"),
            target_item_id: str_field(v, "targetItemId"),
            last_deployment_time_utc: utc_field(v, "lastDeploymentTime"),
        })
        .collect())
}

// ---------------------------------------------------------------------------
// 7. Admin Tenant Settings
// ---------------------------------------------------------------------------

/// Build `GET /v1/admin/tenantsettings`.
pub fn admin_tenant_settings_url() -> String {
    format!("{FABRIC_API_BASE}/admin/tenantsettings")
}

/// Security group referenced on a Fabric Admin Tenant Setting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantSettingSecurityGroup {
    pub graph_id: String,
    pub name: String,
}

/// One tenant setting returned by `GET /v1/admin/tenantsettings`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminTenantSetting {
    pub setting_name: String,
    pub title: String,
    pub enabled: bool,
    pub can_specify_security_groups: bool,
    pub enabled_security_groups: Vec<TenantSettingSecurityGroup>,
    pub tenant_setting_group: Option<String>,
}

/// Parse the JSON payload from `GET /v1/admin/tenantsettings`.
pub fn parse_admin_tenant_settings(body: &str) -> Result<Vec<AdminTenantSetting>, ApiError> {
    let root = parse_json(body, "adminTenantSettings")?;
    let arr = root
        .get("tenantSettings")
        .or_else(|| root.get("value"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ApiError::InvalidResponse(
                "admin tenantsettings response missing `tenantSettings` array".into(),
            )
        })?;
    Ok(arr
        .iter()
        .map(|v| {
            let groups = v
                .get("enabledSecurityGroups")
                .and_then(Value::as_array)
                .map(|g_arr| {
                    g_arr
                        .iter()
                        .map(|g| TenantSettingSecurityGroup {
                            graph_id: str_field(g, "graphId").unwrap_or_default(),
                            name: str_field(g, "name").unwrap_or_default(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            AdminTenantSetting {
                setting_name: str_field(v, "settingName").unwrap_or_default(),
                title: str_field(v, "title").unwrap_or_default(),
                enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                can_specify_security_groups: v
                    .get("canSpecifySecurityGroups")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                enabled_security_groups: groups,
                tenant_setting_group: str_field(v, "tenantSettingGroup"),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn parses_query_activity_runs_payload() {
        let url = query_activity_runs_url("ws-1", "run-42");
        assert_eq!(
            url,
            "https://api.fabric.microsoft.com/v1/workspaces/ws-1/datapipelines/pipelineruns/run-42/queryActivityRuns"
        );
        let req_body = query_activity_runs_body(
            Utc.with_ymd_and_hms(2026, 6, 15, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 6, 15, 1, 0, 0).unwrap(),
            Some("tok-1"),
        );
        assert_eq!(req_body["continuationToken"], "tok-1");

        let json_body = r#"{
            "value": [{
                "activityRunId": "act-1",
                "activityName": "Copy Orders",
                "activityType": "Copy",
                "status": "Failed",
                "activityRunStart": "2026-06-15T00:05:00Z",
                "activityRunEnd": "2026-06-15T00:06:30Z",
                "durationInMs": 90000,
                "error": { "errorCode": "2200", "message": "Timeout expired" }
            }],
            "continuationToken": "next-page"
        }"#;
        let page = parse_query_activity_runs(json_body).unwrap();
        assert_eq!(page.runs.len(), 1);
        assert_eq!(page.runs[0].activity_name, "Copy Orders");
        assert_eq!(page.runs[0].duration_ms, Some(90000));
        assert_eq!(
            page.runs[0].error_message.as_deref(),
            Some("Timeout expired")
        );
        assert_eq!(page.continuation_token.as_deref(), Some("next-page"));
    }

    #[test]
    fn parses_semantic_model_refreshes_payload() {
        let url = semantic_model_refreshes_url("ws-1", "sm-9", Some(10));
        assert_eq!(
            url,
            "https://api.powerbi.com/v1.0/myorg/groups/ws-1/datasets/sm-9/refreshes?$top=10"
        );
        let body = r#"{
            "value": [{
                "requestId": "req-100",
                "refreshType": "Scheduled",
                "status": "Completed",
                "startTime": "2026-06-15T06:00:00Z",
                "endTime": "2026-06-15T06:04:12Z"
            }]
        }"#;
        let refreshes = parse_semantic_model_refreshes(body).unwrap();
        assert_eq!(refreshes.len(), 1);
        assert_eq!(refreshes[0].request_id, "req-100");
        assert_eq!(refreshes[0].status, "Completed");
    }

    #[test]
    fn parses_onelake_data_access_roles_payload() {
        let url = onelake_data_access_roles_url("ws-1", "lh-1");
        assert!(url.ends_with("/workspaces/ws-1/items/lh-1/dataAccessRoles"));
        let body = r#"{
            "value": [{
                "id": "role-1",
                "name": "FinanceReaders",
                "decisionRules": [{
                    "effect": "Permit",
                    "permission": [
                        { "attributeName": "Path", "attributeValueIncludedIn": ["/Tables/fact_gl"] },
                        { "attributeName": "Action", "attributeValueIncludedIn": ["Read"] }
                    ]
                }],
                "members": {
                    "microsoftEntraMembers": [{
                        "objectId": "obj-1",
                        "objectType": "Group",
                        "tenantId": "ten-1"
                    }]
                }
            }]
        }"#;
        let roles = parse_onelake_data_access_roles(body).unwrap();
        assert_eq!(roles.len(), 1);
        assert_eq!(roles[0].name, "FinanceReaders");
        assert_eq!(roles[0].decision_rules[0].paths, vec!["/Tables/fact_gl"]);
        assert_eq!(roles[0].members[0].object_type, "Group");
    }

    #[test]
    fn parses_environment_staging_libraries_payload() {
        let url = environment_staging_libraries_url("ws-1", "env-1");
        assert!(url.ends_with("/workspaces/ws-1/environments/env-1/staging/libraries"));
        let body = r#"{
            "customLibraries": {
                "wheelFiles": ["my_utils-1.2.0-py3-none-any.whl"],
                "jarFiles": ["spark-connector-2.0.jar"]
            },
            "environmentYml": "dependencies:\n  - polars=1.5.0"
        }"#;
        let libs = parse_environment_staging_libraries(body).unwrap();
        assert_eq!(libs.custom_libraries.len(), 2);
        assert!(libs.environment_yml.unwrap().contains("polars"));
    }

    #[test]
    fn parses_variable_library_definition_with_base64_parts() {
        let url = variable_library_get_definition_url("ws-1", "vl-1");
        assert!(url.ends_with("/workspaces/ws-1/variableLibraries/vl-1/getDefinition"));
        let inner = r#"{
            "activeValueSet": "Prod",
            "variables": [
                { "name": "LAKEHOUSE_ID", "type": "String", "value": "lh-prod-01", "note": "Target lakehouse" }
            ]
        }"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(inner.as_bytes());
        let body = json!({
            "definition": {
                "parts": [{
                    "path": "variables.json",
                    "payload": b64,
                    "payloadType": "InlineBase64"
                }]
            }
        })
        .to_string();
        let def = parse_variable_library_definition(&body).unwrap();
        assert_eq!(def.active_value_set.as_deref(), Some("Prod"));
        assert_eq!(def.variables.len(), 1);
        assert_eq!(def.variables[0].name, "LAKEHOUSE_ID");
        assert_eq!(def.variables[0].value, json!("lh-prod-01"));
    }

    #[test]
    fn parses_deployment_pipeline_stage_items_payload() {
        let url = deployment_pipeline_stage_items_url("dp-1", "st-2");
        assert!(url.ends_with("/deploymentPipelines/dp-1/stages/st-2/items"));
        let body = r#"{
            "value": [{
                "itemId": "it-1",
                "itemDisplayName": "Orders Lakehouse",
                "itemType": "Lakehouse",
                "sourceItemId": "it-dev-1",
                "targetItemId": "it-prod-1",
                "lastDeploymentTime": "2026-06-14T18:00:00Z"
            }]
        }"#;
        let items = parse_deployment_pipeline_stage_items(body).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].item_display_name, "Orders Lakehouse");
        assert_eq!(items[0].source_item_id.as_deref(), Some("it-dev-1"));
    }

    #[test]
    fn parses_admin_tenant_settings_payload() {
        assert_eq!(
            admin_tenant_settings_url(),
            "https://api.fabric.microsoft.com/v1/admin/tenantsettings"
        );
        let body = r#"{
            "tenantSettings": [{
                "settingName": "PublishToWeb",
                "title": "Publish to web",
                "enabled": true,
                "canSpecifySecurityGroups": true,
                "enabledSecurityGroups": [
                    { "graphId": "grp-1", "name": "Public Comms" }
                ],
                "tenantSettingGroup": "Export and sharing settings"
            }]
        }"#;
        let settings = parse_admin_tenant_settings(body).unwrap();
        assert_eq!(settings.len(), 1);
        assert_eq!(settings[0].setting_name, "PublishToWeb");
        assert!(settings[0].enabled);
        assert_eq!(settings[0].enabled_security_groups[0].name, "Public Comms");
    }
}
