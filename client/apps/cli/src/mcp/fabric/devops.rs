//! MCP tools: git status and sync, deployment checks, jobs and schedules.
//! They only read: committing, updating, deploying, running and scheduling
//! stay in the app and in `sqlly-cli fabric devops`, where a person confirms.

use std::collections::{BTreeMap, BTreeSet};

use chrono::Utc;
use schemars::JsonSchema;
use serde::Deserialize;
use sqlly_fabric::deployment::stage_assignments;
use sqlly_fabric::devops::report::{self, Report, pick, stage_pair};
use sqlly_fabric::devops::{Coverage, sample, variables};
use sqlly_fabric::rest::FabricClient;
use sqlly_fabric::sample::sample_tenant;
use sqlly_fabric::schedules::schedule_job_types;

use super::{
    ReqwestFabricTransport, TokioSleeper, block_on_live, fabric_token, missing_credentials_message,
    run_live_fabric,
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricGitStatusRequest {
    /// Workspace name or id.
    pub workspace: String,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricDeployCheckRequest {
    /// Deployment pipeline name or id.
    pub pipeline: String,
    /// Stage to deploy from, by name or id. The first stage when left out.
    pub from_stage: Option<String>,
    /// Item names or ids to check. Every item of the stage when left out.
    pub items: Option<Vec<String>>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricModelSourcesRequest {
    /// Workspace name or id.
    pub workspace: String,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricLibraryVariablesRequest {
    /// Workspace names or ids to compare, usually the stages of one pipeline.
    pub workspaces: Vec<String>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricSparkSessionsRequest {
    /// Workspace name or id.
    pub workspace: String,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricItemSchedulesRequest {
    /// Workspace name or id.
    pub workspace: String,
    /// Item name or id.
    pub item: String,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

type Client<'a> = FabricClient<'a, ReqwestFabricTransport, TokioSleeper>;

/// Runs `read` with a client for the token in the environment.
async fn live<F>(tool: &str, read: F) -> Result<String, String>
where
    F: AsyncFnOnce(&Client<'_>) -> Result<Report, String> + Send + 'static,
{
    if fabric_token().is_none() {
        return Err(missing_credentials_message(tool, false));
    }
    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &token);
            read(&client).await.map(|report| report.to_json())
        })
    })
    .await
}

fn sample_workspace(wanted: &str) -> Result<(String, String), String> {
    let tenant = sample_tenant(Utc::now());
    pick("workspace", &tenant.inventory.workspaces, wanted, |w| {
        (w.id.as_str(), w.display_name.as_str())
    })
    .map(|w| (w.id.clone(), w.display_name.clone()))
}

pub async fn handle_git_status(req: FabricGitStatusRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let (id, _) = sample_workspace(&req.workspace)?;
        return Ok(report::git_status(&sample::sync_status(&id)).to_json());
    }
    live("fabric_git_status", async move |client: &Client<'_>| {
        let ws = client.find_workspace(&req.workspace).await?;
        let status = client
            .git_sync_status(&ws.id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(report::git_status(&status))
    })
    .await
}

fn wanted_items(
    all: &[sqlly_fabric::deployment::StageItem],
    wanted: Option<&[String]>,
) -> Result<BTreeSet<String>, String> {
    match wanted {
        None => Ok(all.iter().map(|i| i.item_id.clone()).collect()),
        Some(names) => names
            .iter()
            .map(|name| {
                pick("item", all, name, |i| {
                    (i.item_id.as_str(), i.display_name.as_str())
                })
                .map(|i| i.item_id.clone())
            })
            .collect(),
    }
}

pub async fn handle_deploy_check(req: FabricDeployCheckRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let deployment = sample_tenant(Utc::now()).deployment;
        let found = pick(
            "deployment pipeline",
            &deployment.inventory.pipelines,
            &req.pipeline,
            |p| (p.pipeline.id.as_str(), p.pipeline.display_name.as_str()),
        )?;
        let stages = found.stages.as_ref().map_err(|e| e.to_string())?;
        let (source, target) = stage_pair(stages, req.from_stage.as_deref())?;
        let items = |stage: &str| {
            deployment
                .details
                .iter()
                .filter(|d| d.pipeline_id == found.pipeline.id)
                .flat_map(|d| &d.stage_items)
                .find(|i| i.stage_id == stage)
                .and_then(|i| i.items.as_ref().ok())
                .map(|l| l.items.clone())
                .unwrap_or_default()
        };
        let source_items = items(&source.id);
        let ids = wanted_items(&source_items, req.items.as_deref())?;
        let review = sample::deploy_review(
            &found.pipeline.id,
            &source,
            &target,
            &source_items,
            &items(&target.id),
            &ids,
        );
        return Ok(report::deploy_review(&review).to_json());
    }
    live("fabric_deploy_check", async move |client: &Client<'_>| {
        let (pipeline, source, target) = client
            .find_stages(&req.pipeline, req.from_stage.as_deref())
            .await?;
        let listing = client
            .list_stage_items(&pipeline, &source.id)
            .await
            .map_err(|e| e.to_string())?;
        if !listing.complete {
            return Err("Fabric did not list every item of the stage".into());
        }
        let ids = wanted_items(&listing.items, req.items.as_deref())?;
        let review = client
            .review_deployment(&pipeline, &source.id, &target.id, &ids)
            .await
            .map_err(|e| format!("the deployment cannot be checked: {e:?}"))?;
        Ok(report::deploy_review(&review))
    })
    .await
}

pub async fn handle_model_sources(req: FabricModelSourcesRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let (id, _) = sample_workspace(&req.workspace)?;
        let findings: Vec<_> = sample::model_sources(&sample_tenant(Utc::now()))
            .into_iter()
            .filter(|f| f.model.workspace_id == id)
            .collect();
        return Ok(report::model_sources(&findings, &Coverage::default()).to_json());
    }
    live("fabric_model_sources", async move |client: &Client<'_>| {
        let now = Utc::now();
        let ws = client.find_workspace(&req.workspace).await?;
        let inv = client
            .load_inventory(now)
            .await
            .map_err(|e| e.to_string())?;
        let pipelines = client.load_deployment_inventory(now).await;
        let stages = match &pipelines {
            Ok(found) => stage_assignments(found),
            Err(_) => BTreeMap::new(),
        };
        let (findings, coverage) = client
            .check_model_sources(&ws.id, &inv, &stages, |_, _| {})
            .await;
        let mut out = report::model_sources(&findings, &coverage);
        if let Err(e) = pipelines {
            out.notes.push(format!(
                "Deployment pipelines could not be read, so other stages were not recognized: {e}"
            ));
        }
        Ok(out)
    })
    .await
}

/// Replaces every value with a label that is the same for equal values of one
/// variable. Libraries can hold secrets, and an assistant only needs to know
/// where stages differ.
fn hide_values(rows: &mut [variables::VariableRow]) {
    use variables::StageValue;
    for row in rows {
        let mut seen: Vec<String> = Vec::new();
        for stage in &mut row.values {
            let (StageValue::Value { value, .. } | StageValue::DefaultOnly(value)) = stage else {
                continue;
            };
            let known = seen.iter().position(|v| v == value).unwrap_or_else(|| {
                seen.push(value.clone());
                seen.len() - 1
            });
            *value = format!("hidden value {}", known + 1);
        }
    }
}

pub async fn handle_library_variables(
    req: FabricLibraryVariablesRequest,
) -> Result<String, String> {
    if req.workspaces.is_empty() {
        return Err("name at least one workspace".into());
    }
    if req.sample == Some(true) {
        let found = req
            .workspaces
            .iter()
            .map(|w| sample_workspace(w))
            .collect::<Result<Vec<_>, _>>()?;
        let ids: Vec<String> = found.iter().map(|(id, _)| id.clone()).collect();
        let mut rows = variables::variable_rows(
            &ids,
            &sample::variable_libraries(),
            &sample::variable_uses(),
        );
        hide_values(&mut rows);
        return Ok(report::variables(&found, &rows, &Coverage::default()).to_json());
    }
    live(
        "fabric_library_variables",
        async move |client: &Client<'_>| {
            let mut found = Vec::new();
            for wanted in &req.workspaces {
                let ws = client.find_workspace(wanted).await?;
                found.push((ws.id, ws.display_name));
            }
            let inv = client
                .load_inventory(Utc::now())
                .await
                .map_err(|e| e.to_string())?;
            let ids: Vec<String> = found.iter().map(|(id, _)| id.clone()).collect();
            let (mut rows, coverage) = client.read_variables(&ids, &inv, |_, _| {}).await;
            hide_values(&mut rows);
            Ok(report::variables(&found, &rows, &coverage))
        },
    )
    .await
}

pub async fn handle_spark_sessions(req: FabricSparkSessionsRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let (id, _) = sample_workspace(&req.workspace)?;
        let sessions: Vec<_> = sample::livy_sessions(Utc::now())
            .into_iter()
            .filter(|l| l.item.as_ref().is_none_or(|k| k.workspace_id == id))
            .collect();
        return Ok(report::livy_sessions(&sessions, true).to_json());
    }
    live("fabric_spark_sessions", async move |client: &Client<'_>| {
        let ws = client.find_workspace(&req.workspace).await?;
        let found = client
            .list_livy_sessions(&ws.id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(report::livy_sessions(&found.items, found.complete))
    })
    .await
}

pub async fn handle_item_schedules(req: FabricItemSchedulesRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let (id, _) = sample_workspace(&req.workspace)?;
        let tenant = sample_tenant(Utc::now());
        let items: Vec<_> = tenant.inventory.items_in(&id).cloned().collect();
        let item = pick("item", &items, &req.item, |i| {
            (i.key.item_id.as_str(), i.display_name.as_str())
        })?;
        let found: Vec<_> = sample::schedules(Utc::now())
            .into_iter()
            .filter(|s| s.parsed.item == item.key)
            .collect();
        return Ok(report::schedules(&found, true).to_json());
    }
    live("fabric_item_schedules", async move |client: &Client<'_>| {
        let ws = client.find_workspace(&req.workspace).await?;
        let item = client.find_item(&ws.id, &req.item).await?;
        let Some(job_type) = schedule_job_types(&item.item_type).first() else {
            return Err(format!("{} cannot be scheduled", item.display_name));
        };
        let found = client
            .list_stored_schedules(&item.key, job_type)
            .await
            .map_err(|e| e.to_string())?;
        Ok(report::schedules(&found.items, found.complete))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_values_are_hidden_but_differences_stay_visible() {
        use variables::StageValue;
        let value = |v: &str| StageValue::Value {
            value: v.into(),
            from_set: true,
        };
        let mut rows = vec![variables::VariableRow {
            library: "Settings".into(),
            variable: "api_key".into(),
            values: vec![
                value("s3cret-dev"),
                value("s3cret-prod"),
                StageValue::DefaultOnly("s3cret-dev".into()),
                StageValue::MissingVariable,
            ],
            uses: Vec::new(),
        }];
        hide_values(&mut rows);
        assert_eq!(
            rows[0].values,
            vec![
                value("hidden value 1"),
                value("hidden value 2"),
                StageValue::DefaultOnly("hidden value 1".into()),
                StageValue::MissingVariable,
            ]
        );
    }

    #[tokio::test]
    async fn sample_reads_return_rows() {
        let tenant = sample_tenant(Utc::now());
        let workspace = tenant.inventory.workspaces[0].display_name.clone();
        let text = handle_git_status(FabricGitStatusRequest {
            workspace: workspace.clone(),
            sample: Some(true),
        })
        .await
        .unwrap();
        assert!(text.contains("\"rows\""));
        let pipeline = &tenant.deployment.inventory.pipelines[0].pipeline;
        let text = handle_deploy_check(FabricDeployCheckRequest {
            pipeline: pipeline.display_name.clone(),
            from_stage: None,
            items: None,
            sample: Some(true),
        })
        .await
        .unwrap();
        assert!(text.contains("may_lose_data"));
        assert!(
            handle_spark_sessions(FabricSparkSessionsRequest {
                workspace: "nowhere".into(),
                sample: Some(true),
            })
            .await
            .is_err()
        );
    }
}
