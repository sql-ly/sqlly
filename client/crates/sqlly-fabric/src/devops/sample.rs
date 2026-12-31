//! The sample tenant's DevOps data: Git changes of every kind, a deployment
//! that would drop a column, a Prod model still reading Dev, variables with
//! one broken use, Spark sessions and alert readings.

use std::collections::BTreeSet;

use chrono::{DateTime, Duration, Utc};

use super::alerts::{AlertKind, AlertSample};
use super::deploy::{DeployItem, DeployReview, ItemCheck, Unchecked, needs_table_check};
use super::git::{SyncStatus, parse_sync_status};
use super::repoint::{SourceFinding, check_model, is_candidate};
use super::runs::{LivySession, parse_livy_page};
use super::schedule_edit::StoredSchedule;
use super::variables::{VariableUse, WorkspaceLibrary};
use super::warehouse_schema::{compare, read_schema};
use crate::definition::{DecodedDefinition, DecodedPart, PartKind, decode_definition};
use crate::deployment::{PipelineStage, StageItem, stage_assignments};
use crate::model::{ItemType, ResourceKey};
use crate::sample::{
    DEV_GOLD_LOAD, DEV_SALES, DEV_SILVER_INGEST, DEV_SILVER_TRANSFORM, DEV_WAREHOUSE,
    PROD_GOLD_LOAD, PROD_SALES, SampleTenant, WS_DEV, WS_PROD, sample_schedules,
};
use crate::var_matrix::{VariableLibrarySpec, VariableSpec};

/// The Dev workspace has changes of every kind; the others are in sync.
pub fn sync_status(workspace_id: &str) -> SyncStatus {
    let body = if workspace_id == WS_DEV {
        serde_json::json!({
            "workspaceHead": "7f3a9c1e5b2d4860a1c3e5f70912b4d6e8fa0c2e",
            "remoteCommitHash": "b91d04e7c6a8352f1e0d9c8b7a6f5e4d3c2b1a09",
            "changes": [
                {
                    "itemMetadata": {
                        "itemIdentifier": { "objectId": DEV_SILVER_TRANSFORM, "logicalId": "aa000001-0000-4000-8000-000000000001" },
                        "itemType": "Notebook", "displayName": "SilverTransform"
                    },
                    "workspaceChange": "Modified", "conflictType": "None",
                    "fileChanges": [
                        { "path": "notebook-content.py", "workspaceChange": "Modified", "conflictType": "None" },
                        { "path": ".platform", "workspaceChange": "Modified", "conflictType": "None" }
                    ]
                },
                {
                    "itemMetadata": {
                        "itemIdentifier": { "objectId": DEV_WAREHOUSE, "logicalId": "aa000002-0000-4000-8000-000000000002" },
                        "itemType": "Warehouse", "displayName": "SalesWarehouse"
                    },
                    "remoteChange": "Modified", "conflictType": "None",
                    "fileChanges": [
                        { "path": "dbo/Tables/FactSales.sql", "remoteChange": "Modified", "conflictType": "None" }
                    ]
                },
                {
                    "itemMetadata": {
                        "itemIdentifier": { "objectId": DEV_SALES, "logicalId": "aa000003-0000-4000-8000-000000000003" },
                        "itemType": "SemanticModel", "displayName": "Sales"
                    },
                    "workspaceChange": "Modified", "remoteChange": "Modified", "conflictType": "Conflict",
                    "fileChanges": [
                        { "path": "definition/tables/Sales.tmdl", "workspaceChange": "Modified", "remoteChange": "Modified", "conflictType": "Conflict" }
                    ]
                },
                {
                    "itemMetadata": {
                        "itemIdentifier": { "logicalId": "aa000004-0000-4000-8000-000000000004" },
                        "itemType": "Notebook", "displayName": "OldBackfill"
                    },
                    "workspaceChange": "Deleted", "conflictType": "None"
                }
            ]
        })
        .to_string()
    } else {
        let head = "b91d04e7c6a8352f1e0d9c8b7a6f5e4d3c2b1a09";
        serde_json::json!({ "workspaceHead": head, "remoteCommitHash": head, "changes": [] })
            .to_string()
    };
    parse_sync_status(&body).unwrap_or_default()
}

fn text_definition(path: &str, text: &str) -> DecodedDefinition {
    DecodedDefinition {
        parts: vec![DecodedPart {
            path: path.to_string(),
            kind: PartKind::Text,
            bytes: text.as_bytes().to_vec(),
            sha256: String::new(),
            text: Some(text.to_string()),
        }],
        ..Default::default()
    }
}

fn warehouse_check() -> ItemCheck {
    let read = |sql: &str| read_schema(&text_definition("dbo/Tables/Sales.sql", sql));
    let source = read(
        "CREATE TABLE [dbo].[FactSales] ([OrderId] BIGINT NOT NULL, [Total] DECIMAL (18, 2) NULL, [Region] VARCHAR (20) NULL);\nCREATE TABLE [dbo].[DimStore] ([StoreId] INT NOT NULL, [Name] VARCHAR (100) NULL);",
    );
    let target = read(
        "CREATE TABLE [dbo].[FactSales] ([OrderId] BIGINT NOT NULL, [Total] DECIMAL (18, 2) NULL, [Region] VARCHAR (50) NULL, [Coupon] VARCHAR (20) NULL);\nCREATE TABLE [dbo].[LegacyReturns] ([Id] INT NOT NULL);",
    );
    match (source, target) {
        (Some(source), Some(target)) => ItemCheck::Compared(compare(&source, &target)),
        _ => ItemCheck::Unchecked(Unchecked::NoScripts),
    }
}

/// The review of deploying `selected` from `source` to `target`. The sample
/// warehouse is shown as already deployed, so the check has tables to
/// compare.
pub fn deploy_review(
    pipeline_id: &str,
    source: &PipelineStage,
    target: &PipelineStage,
    source_items: &[StageItem],
    target_items: &[StageItem],
    selected: &BTreeSet<String>,
) -> DeployReview {
    let items = source_items
        .iter()
        .filter(|i| selected.contains(&i.item_id))
        .map(|i| {
            if i.item_type == ItemType::Warehouse {
                return DeployItem {
                    source: i.clone(),
                    target: Some(StageItem {
                        item_id: "6c5d4e3f-0204-4b1a-9c8d-7e6f5a4b3c04".to_string(),
                        source_item_id: Some(i.item_id.clone()),
                        target_item_id: None,
                        ..i.clone()
                    }),
                    pair_is_guess: false,
                    check: warehouse_check(),
                };
            }
            let old = target_items
                .iter()
                .find(|t| t.source_item_id.as_ref() == Some(&i.item_id))
                .cloned();
            let check = match (&old, needs_table_check(&i.item_type)) {
                (Some(_), Err(why)) => ItemCheck::Unchecked(why),
                _ => ItemCheck::NoTables,
            };
            DeployItem {
                source: i.clone(),
                target: old,
                pair_is_guess: false,
                check,
            }
        })
        .collect();
    DeployReview {
        pipeline_id: pipeline_id.to_string(),
        source: source.clone(),
        target: target.clone(),
        items,
    }
}

/// The sample's models, with the Prod one still pointing at Dev.
pub fn model_sources(tenant: &SampleTenant) -> Vec<SourceFinding> {
    let stages = stage_assignments(&tenant.deployment.inventory);
    let definition = |id: &str| {
        tenant
            .definitions
            .iter()
            .find(|(key, _)| key.item_id == id)
            .map(|(_, raw)| decode_definition(raw, usize::MAX))
    };
    tenant
        .inventory
        .items
        .iter()
        .filter(|i| is_candidate(i))
        .filter_map(|model| {
            let id = model.key.item_id.as_str();
            let def = definition(if id == PROD_SALES { DEV_SALES } else { id })?;
            Some(check_model(model, &def, &tenant.inventory, &stages))
        })
        .flatten()
        .collect()
}

const LIBRARY: &str = "Larkspur settings";

pub fn variable_libraries() -> Vec<WorkspaceLibrary> {
    let spec = VariableLibrarySpec {
        library_name: LIBRARY.to_string(),
        variables: [
            ("SourceServer", "String", "erp-dev.larkspur.example"),
            ("DaysToLoad", "Integer", "2"),
            ("NotifyOnFailure", "Boolean", "false"),
        ]
        .map(|(name, value_type, value)| VariableSpec {
            name: name.to_string(),
            value_type: value_type.to_string(),
            default_value: value.to_string(),
            note: None,
        })
        .to_vec(),
        value_sets: [(
            "Production".to_string(),
            [
                (
                    "SourceServer".to_string(),
                    "erp.larkspur.example".to_string(),
                ),
                ("NotifyOnFailure".to_string(), "true".to_string()),
            ]
            .into(),
        )]
        .into(),
    };
    [(WS_DEV, "Default value set"), (WS_PROD, "Production")]
        .map(|(workspace, active)| WorkspaceLibrary {
            key: ResourceKey {
                workspace_id: workspace.to_string(),
                item_id: format!("sample-library-{workspace}"),
            },
            spec: spec.clone(),
            active_set: Some(active.to_string()),
        })
        .to_vec()
}

pub fn variable_uses() -> Vec<VariableUse> {
    let one = |ws: &str, id: &str, name: &str, variable: &str, file: &str| VariableUse {
        library: LIBRARY.to_string(),
        variable: variable.to_string(),
        item: ResourceKey {
            workspace_id: ws.to_string(),
            item_id: id.to_string(),
        },
        item_name: name.to_string(),
        file: file.to_string(),
    };
    const PIPELINE: &str = "pipeline-content.json";
    vec![
        one(
            WS_DEV,
            DEV_SILVER_INGEST,
            "SilverIngest",
            "SourceServer",
            PIPELINE,
        ),
        one(WS_DEV, DEV_GOLD_LOAD, "GoldLoad", "DaysToLoad", PIPELINE),
        one(WS_PROD, PROD_GOLD_LOAD, "GoldLoad", "DaysToLoad", PIPELINE),
        one(
            WS_DEV,
            DEV_SILVER_TRANSFORM,
            "SilverTransform",
            "RetentionDays",
            "notebook-content.py",
        ),
    ]
}

pub fn livy_sessions(now: DateTime<Utc>) -> Vec<LivySession> {
    let ago = |minutes: i64| (now - Duration::minutes(minutes)).to_rfc3339();
    let session = |n: u32, state: &str, start: i64, end: Option<i64>, queued: u32| {
        serde_json::json!({
            "livyId": format!("bb00000{n}-0000-4000-8000-00000000000{n}"),
            "livyName": "SilverTransform",
            "state": state,
            "item": { "workspaceId": WS_DEV, "itemId": DEV_SILVER_TRANSFORM },
            "itemName": "SilverTransform",
            "itemType": "Notebook",
            "jobType": "JupyterSession",
            "operationName": "Notebook run",
            "submitter": { "id": "dana@larkspur.example", "type": "User" },
            "sparkApplicationId": format!("application_1730933685452_000{n}"),
            "submittedDateTime": ago(start + 1),
            "startDateTime": ago(start),
            "endDateTime": end.map(ago),
            "queuedDuration": { "value": queued, "timeUnit": "Seconds" },
            "runningDuration": { "value": (start - end.unwrap_or(0)) * 60, "timeUnit": "Seconds" }
        })
    };
    let body = serde_json::json!({ "value": [
        session(1, "InProgress", 14, None, 22),
        session(2, "Succeeded", 190, Some(171), 41),
        session(3, "Failed", 1500, Some(1493), 380),
    ]});
    parse_livy_page(&body.to_string())
        .map(|page| page.items)
        .unwrap_or_default()
}

pub fn schedules(now: DateTime<Utc>) -> Vec<StoredSchedule> {
    sample_schedules(now)
        .into_iter()
        .map(StoredSchedule::from_sample)
        .collect()
}

/// One reading of each kind that is read as a level.
pub fn alert_samples(now: DateTime<Utc>) -> Vec<AlertSample> {
    [
        (
            AlertKind::LongRunningQuery,
            "GoldLakehouse, session 64",
            1320.0,
        ),
        (AlertKind::MirroringLag, "StoreOrders", 45.0),
        (AlertKind::CapacityUtilization, "larkspur-f64", 91.0),
    ]
    .map(|(kind, subject, value)| AlertSample {
        kind,
        subject: subject.to_string(),
        value,
        observed_at: now,
    })
    .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devops::git::Badge;
    use crate::devops::repoint::Verdict;
    use crate::devops::variables::variable_rows;
    use crate::sample::sample_tenant;

    fn now() -> DateTime<Utc> {
        DateTime::<Utc>::UNIX_EPOCH + Duration::days(20_000)
    }

    #[test]
    fn the_dev_workspace_has_every_kind_of_change() {
        let status = sync_status(WS_DEV);
        for badge in [Badge::Workspace, Badge::Incoming, Badge::Conflict] {
            assert!(status.with_badge(badge).next().is_some(), "{badge:?}");
        }
        assert!(sync_status(WS_PROD).changes.is_empty());
        assert!(sync_status(WS_PROD).workspace_head.is_some());
    }

    #[test]
    fn the_prod_model_reads_the_wrong_stage() {
        let found = model_sources(&sample_tenant(now()));
        let wrong: Vec<_> = found
            .iter()
            .filter(|f| matches!(f.verdict, Verdict::WrongStage { .. }))
            .collect();
        assert_eq!(wrong.len(), 1);
        assert_eq!(wrong[0].model.item_id, PROD_SALES);
    }

    #[test]
    fn the_warehouse_check_finds_the_lost_column() {
        let ItemCheck::Compared(check) = warehouse_check() else {
            panic!("the sample scripts were not read")
        };
        assert_eq!(check.risks.len(), 1);
        assert_eq!(check.risks[0].reasons.len(), 2);
        assert_eq!(check.only_in_target, ["dbo.LegacyReturns"]);
    }

    #[test]
    fn one_variable_is_broken_and_the_lists_are_filled() {
        let workspaces = [WS_DEV.to_string(), WS_PROD.to_string()];
        let rows = variable_rows(&workspaces, &variable_libraries(), &variable_uses());
        let broken: Vec<_> = rows.iter().filter(|r| r.is_broken(&workspaces)).collect();
        assert_eq!(broken.len(), 1);
        assert_eq!(broken[0].variable, "RetentionDays");
        assert_eq!(livy_sessions(now()).len(), 3);
        assert!(!schedules(now()).is_empty());
    }
}
