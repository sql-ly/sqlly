//! The sample tenant's deployment pipeline: "Larkspur Sales" with
//! Development, Test and Production stages over the Dev, Test and Prod
//! workspaces. It shows every state the Environments section has: items
//! never deployed past Dev, a Prod item with no Test counterpart (an
//! orphan), a definition changed in Dev since the last deployment, a Prod
//! pipeline still reading a Dev lakehouse and naming a notebook SQLLY did
//! not load, a Prod definition that cannot be read, and a recent history
//! with a failed deployment.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Duration, Utc};

use super::*;
use crate::deployment::{
    DeploymentInventory, DeploymentOperation, DeploymentPipeline, DeploymentStep, OperationStatus,
    PipelineDetail, PipelineStage, PipelineSummary, PreDeploymentCounts, PreDeploymentState,
    Principal, StageItem, StageItems,
};
use crate::rest::Listing;

pub(super) const WS_TEST: &str = "b5e1c3d7-4a2f-4c6b-9d8e-7f1a2b3c4d56";

pub(super) const TEST_SILVER: &str = "6c5d4e3f-0202-4b1a-9c8d-7e6f5a4b3c02";
pub(super) const TEST_GOLD: &str = "6c5d4e3f-0203-4b1a-9c8d-7e6f5a4b3c03";
pub(super) const TEST_GOLD_SQL: &str = "6c5d4e3f-0205-4b1a-9c8d-7e6f5a4b3c05";
const TEST_GOLD_LOAD: &str = "6c5d4e3f-0206-4b1a-9c8d-7e6f5a4b3c06";
const TEST_SALES: &str = "6c5d4e3f-0209-4b1a-9c8d-7e6f5a4b3c09";
const TEST_REPORT: &str = "6c5d4e3f-020a-4b1a-9c8d-7e6f5a4b3c0a";
/// Only in Prod: removed upstream long ago; deploying never deletes it.
pub(super) const PROD_LEGACY: &str = "9e8d7c6b-010b-4f5e-a4d3-c2b1a0f9e80b";
/// A notebook ID in the Prod pipeline that matches no loaded item.
pub(super) const GHOST_NOTEBOOK: &str = "7c0ffee0-0404-4abc-8def-0123456789ab";

const PIPELINE: &str = "d3b2a190-5e4f-4c7d-8a6b-1f2e3d4c5b6a";
const STAGE_DEV: &str = "d3b2a190-0000-4c7d-8a6b-1f2e3d4c5b00";
const STAGE_TEST: &str = "d3b2a190-0001-4c7d-8a6b-1f2e3d4c5b01";
const STAGE_PROD: &str = "d3b2a190-0002-4c7d-8a6b-1f2e3d4c5b02";

const DEV_HOST: &str = "larkspur-dev.datawarehouse.fabric.example";
const TEST_HOST: &str = "larkspur-test.datawarehouse.fabric.example";
const PROD_HOST: &str = "larkspur-prod.datawarehouse.fabric.example";

pub(super) fn test_workspace() -> Workspace {
    workspace(WS_TEST, "Larkspur Sales [Test]", "Sales analytics, test")
}

pub(super) fn test_items() -> Vec<Item> {
    vec![
        item(
            WS_TEST,
            TEST_SILVER,
            "Lakehouse",
            "SilverLakehouse",
            Some("Cleaned, conformed tables"),
        ),
        item(
            WS_TEST,
            TEST_GOLD,
            "Lakehouse",
            "GoldLakehouse",
            Some("Reporting-ready tables"),
        ),
        item(WS_TEST, TEST_GOLD_SQL, "SQLEndpoint", "GoldLakehouse", None),
        item(
            WS_TEST,
            TEST_GOLD_LOAD,
            "DataPipeline",
            "GoldLoad",
            Some("Silver to Gold, hourly"),
        ),
        item(WS_TEST, TEST_SALES, "SemanticModel", "Sales", None),
        item(WS_TEST, TEST_REPORT, "Report", "Daily Revenue", None),
    ]
}

pub(super) fn prod_orphan() -> Item {
    item(
        WS_PROD,
        PROD_LEGACY,
        "Report",
        "Legacy Revenue",
        Some("Replaced by Daily Revenue"),
    )
}

const DEV_TO_TEST: &[(&str, &str)] = &[
    (DEV_SILVER, TEST_SILVER),
    (DEV_GOLD, TEST_GOLD),
    (DEV_GOLD_SQL, TEST_GOLD_SQL),
    (DEV_SALES, TEST_SALES),
    (WS_DEV, WS_TEST),
    (DEV_HOST, TEST_HOST),
];

const DEV_TO_PROD: &[(&str, &str)] = &[
    (DEV_GOLD, PROD_GOLD),
    (DEV_GOLD_SQL, PROD_GOLD_SQL),
    (DEV_SALES, PROD_SALES),
    (WS_DEV, WS_PROD),
    (DEV_HOST, PROD_HOST),
];

/// `def` with each text part's `from` strings replaced by `to`: the copy a
/// deployment would have made in another stage.
fn retarget(def: RawDefinition, map: &[(&str, &str)]) -> RawDefinition {
    let parts = def
        .parts
        .into_iter()
        .map(|p| {
            let Ok(bytes) = STANDARD.decode(&p.payload) else {
                return p;
            };
            let Ok(mut text) = String::from_utf8(bytes) else {
                return p;
            };
            for (from, to) in map {
                text = text.replace(from, to);
            }
            RawPart {
                payload: STANDARD.encode(text.as_bytes()),
                ..p
            }
        })
        .collect();
    RawDefinition { parts, ..def }
}

/// Prod's GoldLoad: the older query, its input still the Dev Bronze
/// lakehouse, and a cleanup step naming a notebook no loaded workspace has.
fn prod_gold_load() -> String {
    format!(
        r#"{{
  "properties": {{
    "activities": [
      {{
        "name": "Copy orders to Gold",
        "type": "Copy",
        "typeProperties": {{
          "source": {{ "type": "LakehouseTableSource", "sqlReaderQuery": "SELECT OrderId, CustomerId, Total, Region, Tags, OrderTs FROM bronze.raw_orders" }},
          "sink": {{ "type": "LakehouseTableSink", "tableActionOption": "Append" }}
        }},
        "inputs": [
          {{ "referenceName": "BronzeLakehouse", "type": "Lakehouse", "artifactId": "{DEV_BRONZE}", "workspaceId": "{WS_DEV}" }}
        ],
        "outputs": [
          {{ "referenceName": "GoldLakehouse", "type": "Lakehouse", "artifactId": "{PROD_GOLD}", "workspaceId": "{WS_PROD}" }}
        ]
      }},
      {{
        "name": "Clean up staging",
        "type": "TridentNotebook",
        "dependsOn": [ {{ "activity": "Copy orders to Gold", "dependencyConditions": [ "Succeeded" ] }} ],
        "typeProperties": {{ "notebookId": "{GHOST_NOTEBOOK}", "workspaceId": "{WS_PROD}" }}
      }}
    ]
  }}
}}
"#
    )
}

/// Definitions for Test and Prod items.
pub(super) fn definitions() -> Vec<(ResourceKey, RawDefinition)> {
    vec![
        (
            key(WS_TEST, TEST_GOLD_LOAD),
            retarget(
                pipeline_def(&gold_load_pipeline(false), "GoldLoad"),
                DEV_TO_TEST,
            ),
        ),
        // Test still has yesterday's measure: Dev changed since deploying.
        (
            key(WS_TEST, TEST_SALES),
            retarget(sales_model(true), DEV_TO_TEST),
        ),
        (
            key(WS_TEST, TEST_REPORT),
            retarget(report("Daily Revenue"), DEV_TO_TEST),
        ),
        (
            key(WS_PROD, PROD_GOLD_LOAD),
            pipeline_def(&prod_gold_load(), "GoldLoad"),
        ),
        (
            key(WS_PROD, PROD_REPORT),
            retarget(report("Daily Revenue"), DEV_TO_PROD),
        ),
    ]
}

fn stage(id: &str, order: u32, name: &str, ws: &str, ws_name: &str) -> PipelineStage {
    PipelineStage {
        id: id.to_string(),
        order,
        display_name: name.to_string(),
        description: None,
        workspace_id: Some(ws.to_string()),
        workspace_name: Some(ws_name.to_string()),
        is_public: order == 2,
    }
}

fn stage_item(
    id: &str,
    name: &str,
    ty: &str,
    source: Option<&str>,
    target: Option<&str>,
    deployed: Option<DateTime<Utc>>,
) -> StageItem {
    StageItem {
        item_id: id.to_string(),
        display_name: name.to_string(),
        item_type: ItemType::from_api(ty),
        source_item_id: source.map(str::to_string),
        target_item_id: target.map(str::to_string),
        last_deployment_time: deployed,
    }
}

fn listing(items: Vec<StageItem>) -> Result<Listing<StageItem>, crate::rest::ApiError> {
    Ok(Listing {
        items,
        complete: true,
    })
}

#[allow(clippy::too_many_arguments)]
fn step(
    index: u32,
    ty: &str,
    source: (&str, &str),
    target: Option<(&str, &str)>,
    pre: PreDeploymentState,
    status: OperationStatus,
    error: Option<&str>,
) -> DeploymentStep {
    DeploymentStep {
        index,
        description: format!("{ty}Deployment"),
        status,
        pre_state: Some(pre),
        item_type: Some(ItemType::from_api(ty)),
        source_item_id: Some(source.0.to_string()),
        source_name: Some(source.1.to_string()),
        target_item_id: target.map(|t| t.0.to_string()),
        target_name: target.map(|t| t.1.to_string()),
        error: error.map(str::to_string),
    }
}

fn person(name: &str, upn: &str) -> Principal {
    Principal {
        id: Some("5a9e1c7b-3d2f-4e6a-8b0c-1d2e3f4a5b6c".to_string()),
        kind: Some("User".to_string()),
        display_name: Some(name.to_string()),
        user_principal_name: Some(upn.to_string()),
    }
}

fn operations(now: DateTime<Utc>) -> Vec<DeploymentOperation> {
    use OperationStatus::{Failed, Succeeded};
    use PreDeploymentState::{Different, New, NoDifference};
    let op = |n: u32, hours: i64, source: &str, target: &str| DeploymentOperation {
        id: format!("0e9d8c7b-6a5f-4e3d-9c2b-1a0f9e8d7c{n:02}"),
        kind: "Deploy".to_string(),
        status: Succeeded,
        last_updated: Some(now - Duration::hours(hours) + Duration::minutes(3)),
        started: Some(now - Duration::hours(hours)),
        ended: Some(now - Duration::hours(hours) + Duration::minutes(3)),
        source_stage_id: Some(source.to_string()),
        target_stage_id: Some(target.to_string()),
        note: None,
        note_truncated: false,
        performed_by: Some(person("Dana Whitfield", SQL_IDENTITY)),
        counts: None,
        steps: None,
    };
    vec![
        DeploymentOperation {
            note: Some(
                "Hotfix: load Gold straight from Bronze while Silver is rebuilt".to_string(),
            ),
            counts: Some(PreDeploymentCounts {
                new_items: Some(0),
                different_items: Some(1),
                unchanged_items: Some(1),
            }),
            steps: Some(vec![
                step(
                    0,
                    "DataPipeline",
                    (TEST_GOLD_LOAD, "GoldLoad"),
                    Some((PROD_GOLD_LOAD, "GoldLoad")),
                    Different,
                    Succeeded,
                    None,
                ),
                step(
                    1,
                    "Report",
                    (TEST_REPORT, "Daily Revenue"),
                    Some((PROD_REPORT, "Daily Revenue")),
                    NoDifference,
                    Succeeded,
                    None,
                ),
            ]),
            ..op(1, 20, STAGE_TEST, STAGE_PROD)
        },
        DeploymentOperation {
            counts: Some(PreDeploymentCounts {
                new_items: Some(1),
                different_items: Some(2),
                unchanged_items: Some(1),
            }),
            steps: Some(vec![
                step(
                    0,
                    "Lakehouse",
                    (DEV_SILVER, "SilverLakehouse"),
                    None,
                    New,
                    Succeeded,
                    None,
                ),
                step(
                    1,
                    "Lakehouse",
                    (DEV_GOLD, "GoldLakehouse"),
                    Some((TEST_GOLD, "GoldLakehouse")),
                    NoDifference,
                    Succeeded,
                    None,
                ),
                step(
                    2,
                    "DataPipeline",
                    (DEV_GOLD_LOAD, "GoldLoad"),
                    Some((TEST_GOLD_LOAD, "GoldLoad")),
                    Different,
                    Succeeded,
                    None,
                ),
                step(
                    3,
                    "Report",
                    (DEV_REPORT, "Daily Revenue"),
                    Some((TEST_REPORT, "Daily Revenue")),
                    Different,
                    Succeeded,
                    None,
                ),
            ]),
            ..op(2, 26, STAGE_DEV, STAGE_TEST)
        },
        DeploymentOperation {
            status: Failed,
            performed_by: Some(Principal {
                id: Some("8c7b6a59-4e3d-4c2b-9a1f-0e9d8c7b6a59".to_string()),
                kind: Some("ServicePrincipal".to_string()),
                display_name: Some("larkspur-release".to_string()),
                user_principal_name: None,
            }),
            counts: Some(PreDeploymentCounts {
                new_items: None,
                different_items: Some(1),
                unchanged_items: None,
            }),
            steps: Some(vec![step(
                0,
                "SemanticModel",
                (DEV_SALES, "Sales"),
                Some((TEST_SALES, "Sales")),
                Different,
                Failed,
                Some(
                    "DatasetDeploymentFailed: The data source credentials for Sales are missing in the target stage.",
                ),
            )]),
            ..op(3, 50, STAGE_DEV, STAGE_TEST)
        },
        // Older than the rest: its items were never read, as on a live
        // tenant before you open one.
        op(4, 24 * 6, STAGE_TEST, STAGE_PROD),
    ]
}

pub struct SampleDeployment {
    pub inventory: DeploymentInventory,
    pub details: Vec<PipelineDetail>,
}

pub(super) fn deployment(now: DateTime<Utc>) -> SampleDeployment {
    let pipeline = DeploymentPipeline {
        id: PIPELINE.to_string(),
        display_name: "Larkspur Sales".to_string(),
        description: Some("Dev to Test to Prod for sales analytics".to_string()),
    };
    let stages = vec![
        stage(STAGE_DEV, 0, "Development", WS_DEV, "Larkspur Sales [Dev]"),
        stage(STAGE_TEST, 1, "Test", WS_TEST, "Larkspur Sales [Test]"),
        stage(
            STAGE_PROD,
            2,
            "Production",
            WS_PROD,
            "Larkspur Sales [Prod]",
        ),
    ];
    let to_test = Some(now - Duration::hours(26));
    let to_prod = Some(now - Duration::hours(20));
    let dev = vec![
        stage_item(DEV_BRONZE, "BronzeLakehouse", "Lakehouse", None, None, None),
        stage_item(
            DEV_SILVER,
            "SilverLakehouse",
            "Lakehouse",
            None,
            Some(TEST_SILVER),
            None,
        ),
        stage_item(
            DEV_GOLD,
            "GoldLakehouse",
            "Lakehouse",
            None,
            Some(TEST_GOLD),
            None,
        ),
        stage_item(
            DEV_WAREHOUSE,
            "SalesWarehouse",
            "Warehouse",
            None,
            None,
            None,
        ),
        stage_item(
            DEV_GOLD_SQL,
            "GoldLakehouse",
            "SQLEndpoint",
            None,
            Some(TEST_GOLD_SQL),
            None,
        ),
        stage_item(
            DEV_GOLD_LOAD,
            "GoldLoad",
            "DataPipeline",
            None,
            Some(TEST_GOLD_LOAD),
            None,
        ),
        stage_item(
            DEV_SILVER_INGEST,
            "SilverIngest",
            "DataPipeline",
            None,
            None,
            None,
        ),
        stage_item(
            DEV_SILVER_TRANSFORM,
            "SilverTransform",
            "Notebook",
            None,
            None,
            None,
        ),
        stage_item(
            DEV_SALES,
            "Sales",
            "SemanticModel",
            None,
            Some(TEST_SALES),
            None,
        ),
        stage_item(
            DEV_REPORT,
            "Daily Revenue",
            "Report",
            None,
            Some(TEST_REPORT),
            None,
        ),
        stage_item(DEV_REFLEX, "Stock Alerts", "Reflex", None, None, None),
    ];
    let test = vec![
        stage_item(
            TEST_SILVER,
            "SilverLakehouse",
            "Lakehouse",
            Some(DEV_SILVER),
            None,
            to_test,
        ),
        stage_item(
            TEST_GOLD,
            "GoldLakehouse",
            "Lakehouse",
            Some(DEV_GOLD),
            Some(PROD_GOLD),
            to_test,
        ),
        stage_item(
            TEST_GOLD_SQL,
            "GoldLakehouse",
            "SQLEndpoint",
            Some(DEV_GOLD_SQL),
            Some(PROD_GOLD_SQL),
            to_test,
        ),
        stage_item(
            TEST_GOLD_LOAD,
            "GoldLoad",
            "DataPipeline",
            Some(DEV_GOLD_LOAD),
            Some(PROD_GOLD_LOAD),
            to_test,
        ),
        stage_item(
            TEST_SALES,
            "Sales",
            "SemanticModel",
            Some(DEV_SALES),
            Some(PROD_SALES),
            to_test,
        ),
        stage_item(
            TEST_REPORT,
            "Daily Revenue",
            "Report",
            Some(DEV_REPORT),
            Some(PROD_REPORT),
            to_test,
        ),
    ];
    let prod = vec![
        stage_item(
            PROD_GOLD,
            "GoldLakehouse",
            "Lakehouse",
            Some(TEST_GOLD),
            None,
            to_prod,
        ),
        stage_item(
            PROD_GOLD_SQL,
            "GoldLakehouse",
            "SQLEndpoint",
            Some(TEST_GOLD_SQL),
            None,
            to_prod,
        ),
        stage_item(
            PROD_GOLD_LOAD,
            "GoldLoad",
            "DataPipeline",
            Some(TEST_GOLD_LOAD),
            None,
            to_prod,
        ),
        stage_item(
            PROD_SALES,
            "Sales",
            "SemanticModel",
            Some(TEST_SALES),
            None,
            to_prod,
        ),
        stage_item(
            PROD_REPORT,
            "Daily Revenue",
            "Report",
            Some(TEST_REPORT),
            None,
            to_prod,
        ),
        stage_item(
            PROD_LEGACY,
            "Legacy Revenue",
            "Report",
            None,
            None,
            Some(now - Duration::days(90)),
        ),
    ];
    let detail = PipelineDetail {
        pipeline_id: PIPELINE.to_string(),
        stage_items: vec![
            StageItems {
                stage_id: STAGE_DEV.to_string(),
                items: listing(dev),
            },
            StageItems {
                stage_id: STAGE_TEST.to_string(),
                items: listing(test),
            },
            StageItems {
                stage_id: STAGE_PROD.to_string(),
                items: listing(prod),
            },
        ],
        operations: Ok(operations(now)),
    };
    SampleDeployment {
        inventory: DeploymentInventory {
            pipelines: vec![PipelineSummary {
                pipeline,
                stages: Ok(stages),
            }],
            complete: true,
            observed_at: now,
        },
        details: vec![detail],
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::cross_env::{EnvIndex, FindingKind, workspace_envs};
    use crate::definition::decode_definition;
    use crate::deployment::{
        StageComparison, StageDefinitions, StageStatus, apply_stage_labels, compare_stages,
        stage_assignments,
    };
    use crate::snapshot::{DefinitionStatus, Snapshot, build_snapshot, snapshot_item};

    fn now() -> DateTime<Utc> {
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 12, 10, 12, 0, 0).unwrap()
    }

    fn stage_snapshot(t: &SampleTenant, ws: &str) -> Snapshot {
        let denied: BTreeSet<&ResourceKey> = t.denied_definitions.iter().collect();
        let items = t
            .inventory
            .items_in(ws)
            .map(|i| {
                if denied.contains(&i.key) {
                    return snapshot_item(i, DefinitionStatus::Denied("403".into()), None);
                }
                match t.definitions.iter().find(|(k, _)| k == &i.key) {
                    Some((_, raw)) => {
                        let d = decode_definition(raw, 1 << 20);
                        snapshot_item(i, DefinitionStatus::Captured, Some(&d))
                    }
                    None => snapshot_item(i, DefinitionStatus::NotSupported, None),
                }
            })
            .collect();
        build_snapshot(
            "s",
            now(),
            ws,
            ws,
            items,
            true,
            Vec::new(),
            FactSource::SampleData,
        )
    }

    fn compare(t: &SampleTenant, a: usize, b: usize, ws: (&str, &str)) -> StageComparison {
        let detail = &t.deployment.details[0];
        let lists: Vec<&[StageItem]> = detail
            .stage_items
            .iter()
            .map(|s| s.items.as_ref().unwrap().items.as_slice())
            .collect();
        let (source, target) = (stage_snapshot(t, ws.0), stage_snapshot(t, ws.1));
        let defs = StageDefinitions {
            source: &source,
            target: &target,
        };
        compare_stages(&lists, a, b, Some(&defs), 1000)
    }

    fn status_of(cmp: &StageComparison, name: &str, ty: &str) -> StageStatus {
        cmp.rows
            .iter()
            .find(|r| r.name() == name && r.item_type.api_name() == ty)
            .unwrap_or_else(|| panic!("no row {name}"))
            .status
    }

    #[test]
    fn dev_to_test_shows_undeployed_items_and_a_definition_changed_in_dev() {
        let t = sample_tenant(now());
        let cmp = compare(&t, 0, 1, (WS_DEV, WS_TEST));
        assert_eq!(
            status_of(&cmp, "SilverIngest", "DataPipeline"),
            StageStatus::NotDeployed
        );
        assert_eq!(
            status_of(&cmp, "GoldLoad", "DataPipeline"),
            StageStatus::Same
        );
        assert_eq!(
            status_of(&cmp, "Sales", "SemanticModel"),
            StageStatus::Different
        );
        assert_eq!(
            status_of(&cmp, "Daily Revenue", "Report"),
            StageStatus::Same
        );
        assert!(!cmp.pairing_not_reported);
    }

    #[test]
    fn test_to_prod_shows_the_orphan_the_changed_pipeline_and_no_access() {
        let t = sample_tenant(now());
        let cmp = compare(&t, 1, 2, (WS_TEST, WS_PROD));
        assert_eq!(
            status_of(&cmp, "Legacy Revenue", "Report"),
            StageStatus::OnlyInTarget
        );
        assert_eq!(
            status_of(&cmp, "GoldLoad", "DataPipeline"),
            StageStatus::Different
        );
        assert_eq!(
            status_of(&cmp, "Sales", "SemanticModel"),
            StageStatus::NoAccess
        );
        assert_eq!(
            status_of(&cmp, "Daily Revenue", "Report"),
            StageStatus::Same
        );
        assert_eq!(
            status_of(&cmp, "SilverLakehouse", "Lakehouse"),
            StageStatus::NotDeployed
        );
    }

    #[test]
    fn prod_gold_load_reads_a_dev_lakehouse_and_names_an_unknown_notebook() {
        let t = sample_tenant(now());
        let mut workspaces = t.inventory.workspaces.clone();
        let assignments = stage_assignments(&t.deployment.inventory);
        apply_stage_labels(&mut workspaces, &assignments);
        let envs = workspace_envs(&workspaces, &assignments);
        let index = EnvIndex::new(&t.inventory.items, &workspaces, &envs);
        let decoded: BTreeMap<ResourceKey, _> = t
            .definitions
            .iter()
            .map(|(k, raw)| (k.clone(), decode_definition(raw, 1 << 20)))
            .collect();
        let defs: Vec<_> = decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
        let found = index.scan_definitions(&defs);
        let prod_load = key(WS_PROD, PROD_GOLD_LOAD);
        assert!(found.iter().any(|f| f.owner == prod_load
            && f.kind
                == FindingKind::CrossEnvironment {
                    target: key(WS_DEV, DEV_BRONZE)
                }
            && f.location
                == crate::cross_env::FindingLocation::JsonPointer(
                    "/properties/activities/0/inputs/0/artifactId".into()
                )));
        assert!(found.iter().any(|f| f.owner == prod_load
            && f.kind == FindingKind::UnknownId
            && f.id == GHOST_NOTEBOOK));
        // Dev and Test definitions only name their own stage's items.
        assert!(found.iter().all(|f| f.owner == prod_load), "{found:?}");
    }

    #[test]
    fn history_is_newest_first_with_a_failure_and_an_unread_deployment() {
        let t = sample_tenant(now());
        let ops = t.deployment.details[0].operations.as_ref().unwrap();
        assert!(ops.windows(2).all(|w| w[0].when() >= w[1].when()));
        assert!(ops.iter().any(|o| o.status == OperationStatus::Failed));
        assert!(ops.iter().any(|o| o.steps.is_none()));
        let ids: BTreeSet<&str> = ops.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids.len(), ops.len());
    }
}
