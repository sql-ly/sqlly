//! Deploying selected items from one pipeline stage to the next, after a
//! check of what the target's tables could lose.
//!
//! Sent with Deploy Stage Content
//! (<https://learn.microsoft.com/en-us/rest/api/fabric/core/deployment-pipelines/deploy-stage-content>).
//! The stages, items and tables are read again right before the deployment;
//! it is sent only when they still match what the user reviewed.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::warehouse_schema::{SchemaCheck, compare, read_schema};
use super::{SendError, not_sent};
use crate::definition::decode_definition;
use crate::deployment::{PairBasis, PipelineStage, StageItem, pair_stages};
use crate::model::{ItemType, ListingFailure, ResourceKey};
use crate::plane::Plane;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Method, Sleeper, encode_path_segment,
    json_str, non_empty, parse_page, short_reason,
};
use crate::write_plan::{ConfirmedWrite, WritePlan, WriteRisk};

/// Items one deployment may name.
pub const MAX_ITEMS: usize = 300;
pub const MAX_NOTE_CHARS: usize = 1024;
/// Larger definition files are reported as not checked.
const MAX_PART_BYTES: usize = 8 * 1024 * 1024;

/// Why an item's tables were not compared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unchecked {
    /// The definition could not be read from the source or the target. Only
    /// the kind of failure, so two reviews of the same state are equal.
    Unreadable(ListingFailure),
    /// The definition holds no table scripts SQLLY can read.
    NoScripts,
    /// The definition of this item type does not describe its tables.
    TypeNotDescribed,
    /// SQLLY does not know whether this item type holds tables.
    UnknownType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemCheck {
    /// The item is new in the target, or its type holds no tables.
    NoTables,
    Compared(SchemaCheck),
    Unchecked(Unchecked),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeployItem {
    pub source: StageItem,
    /// The item it overwrites; `None` when it is new in the target.
    pub target: Option<StageItem>,
    /// Fabric did not confirm the pair; it was matched by type and name.
    pub pair_is_guess: bool,
    pub check: ItemCheck,
}

/// One deployment as it stands now: what it would overwrite and risk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeployReview {
    pub pipeline_id: String,
    pub source: PipelineStage,
    pub target: PipelineStage,
    pub items: Vec<DeployItem>,
}

impl DeployReview {
    /// Tables that could lose data, as `(item, risk)`.
    pub fn risks(&self) -> impl Iterator<Item = (&str, &super::warehouse_schema::TableRisk)> {
        self.items.iter().flat_map(|i| {
            let risks = match &i.check {
                ItemCheck::Compared(c) => c.risks.as_slice(),
                _ => &[],
            };
            risks
                .iter()
                .map(move |r| (i.source.display_name.as_str(), r))
        })
    }

    /// Whether some item or table could not be checked.
    pub fn has_unchecked(&self) -> bool {
        self.items.iter().any(|i| match &i.check {
            ItemCheck::NoTables => false,
            ItemCheck::Compared(c) => !c.unread.is_empty(),
            ItemCheck::Unchecked(_) => true,
        })
    }

    /// The name to confirm: the target workspace, else the stage.
    pub fn target_name(&self) -> &str {
        self.target
            .workspace_name
            .as_deref()
            .unwrap_or(&self.target.display_name)
    }
}

/// Why a deployment cannot be reviewed or planned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeployRefusal {
    NothingSelected,
    TooManyItems(usize),
    NoteTooLong(usize),
    /// Fabric deploys to the next stage only.
    NotNextStage,
    /// One of the stages has no workspace.
    NoWorkspace(String),
    /// These item ids are not in the source stage any more.
    ItemsGone(usize),
    /// Fabric did not list every item of a stage.
    IncompleteListing,
    Api(ApiError),
}

impl From<ApiError> for DeployRefusal {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

pub(super) fn needs_table_check(item_type: &ItemType) -> Result<bool, Unchecked> {
    match item_type {
        ItemType::Warehouse | ItemType::SqlDatabase => Ok(true),
        ItemType::Lakehouse
        | ItemType::SqlEndpoint
        | ItemType::MirroredDatabase
        | ItemType::Eventhouse
        | ItemType::KqlDatabase
        | ItemType::SemanticModel => Err(Unchecked::TypeNotDescribed),
        ItemType::Other(name) => match name.as_str() {
            "VariableLibrary" | "Reflex" | "PaginatedReport" | "Dashboard" | "DataAgent"
            | "UserDataFunction" => Ok(false),
            _ => Err(Unchecked::UnknownType),
        },
        _ => Ok(false),
    }
}

/// The deployment of exactly the reviewed items.
pub fn plan_deploy(review: &DeployReview, note: &str) -> Result<WritePlan, DeployRefusal> {
    if review.items.is_empty() {
        // Fabric deploys everything when no item is named.
        return Err(DeployRefusal::NothingSelected);
    }
    if review.items.len() > MAX_ITEMS {
        return Err(DeployRefusal::TooManyItems(review.items.len()));
    }
    let note = note.trim();
    let length = note.chars().count();
    if length > MAX_NOTE_CHARS {
        return Err(DeployRefusal::NoteTooLong(length));
    }
    let items: Vec<_> = review
        .items
        .iter()
        .map(|i| {
            json!({
                "sourceItemId": i.source.item_id,
                "itemType": i.source.item_type.api_name(),
            })
        })
        .collect();
    let mut body = json!({
        "sourceStageId": review.source.id,
        "targetStageId": review.target.id,
        "items": items,
    });
    if !note.is_empty() {
        body["note"] = json!(note);
    }
    let risky = review.risks().next().is_some() || review.has_unchecked();
    Ok(WritePlan {
        operation: "devops.deploy",
        plane: Plane::Fabric,
        method: Method::Post,
        url: format!(
            "{}/deploymentPipelines/{}/deploy",
            Plane::Fabric.base_url(),
            encode_path_segment(&review.pipeline_id)
        ),
        body: Some(body.to_string()),
        target: review.target_name().to_string(),
        risk: if risky {
            WriteRisk::High
        } else {
            WriteRisk::Medium
        },
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    async fn check_tables(&self, source: &ResourceKey, target: &ResourceKey) -> ItemCheck {
        let mut schemas = Vec::with_capacity(2);
        for key in [source, target] {
            let raw = match self.get_definition(key).await {
                Ok(raw) => raw,
                Err(e) => return ItemCheck::Unchecked(Unchecked::Unreadable(e.listing_failure())),
            };
            match read_schema(&decode_definition(&raw, MAX_PART_BYTES)) {
                Some(schema) => schemas.push(schema),
                None => return ItemCheck::Unchecked(Unchecked::NoScripts),
            }
        }
        ItemCheck::Compared(compare(&schemas[0], &schemas[1]))
    }

    /// Reads both stages and compares the tables of every selected item with
    /// the one it would overwrite.
    pub async fn review_deployment(
        &self,
        pipeline_id: &str,
        source_stage_id: &str,
        target_stage_id: &str,
        item_ids: &BTreeSet<String>,
    ) -> Result<DeployReview, DeployRefusal> {
        if item_ids.is_empty() {
            return Err(DeployRefusal::NothingSelected);
        }
        if item_ids.len() > MAX_ITEMS {
            return Err(DeployRefusal::TooManyItems(item_ids.len()));
        }
        let stages = self.list_pipeline_stages(pipeline_id).await?;
        let stage = |id: &str| stages.items.iter().find(|s| s.id == id).cloned();
        let (Some(source), Some(target)) = (stage(source_stage_id), stage(target_stage_id)) else {
            return Err(DeployRefusal::IncompleteListing);
        };
        if target.order != source.order + 1 {
            return Err(DeployRefusal::NotNextStage);
        }
        let workspace = |s: &PipelineStage| {
            s.workspace_id
                .clone()
                .ok_or_else(|| DeployRefusal::NoWorkspace(s.display_name.clone()))
        };
        let (source_ws, target_ws) = (workspace(&source)?, workspace(&target)?);
        let source_items = self.list_stage_items(pipeline_id, &source.id).await?;
        let target_items = self.list_stage_items(pipeline_id, &target.id).await?;
        if !source_items.complete || !target_items.complete {
            return Err(DeployRefusal::IncompleteListing);
        }
        let pairs = pair_stages(
            &[source_items.items.as_slice(), target_items.items.as_slice()],
            0,
            1,
        )
        .pairs;

        let mut selected: Vec<StageItem> = source_items
            .items
            .into_iter()
            .filter(|i| item_ids.contains(&i.item_id))
            .collect();
        if selected.len() != item_ids.len() {
            return Err(DeployRefusal::ItemsGone(item_ids.len() - selected.len()));
        }
        selected.sort_by(|a, b| a.item_id.cmp(&b.item_id));

        let mut items = Vec::with_capacity(selected.len());
        for item in selected {
            let pair = pairs.get(&item.item_id.to_ascii_lowercase());
            let overwritten = pair.and_then(|(id, _)| {
                target_items
                    .items
                    .iter()
                    .find(|t| t.item_id.eq_ignore_ascii_case(id))
                    .cloned()
            });
            let check = match (&overwritten, needs_table_check(&item.item_type)) {
                (_, Ok(false)) => ItemCheck::NoTables,
                // Fabric names a target item that its own listing lacks: the
                // item is not new, it only cannot be compared.
                (None, _) if item.target_item_id.is_some() => {
                    ItemCheck::Unchecked(Unchecked::Unreadable(ListingFailure::NotFound))
                }
                (None, _) => ItemCheck::NoTables,
                (_, Err(why)) => ItemCheck::Unchecked(why),
                (Some(old), Ok(true)) => {
                    let key = |ws: &str, id: &str| ResourceKey {
                        workspace_id: ws.to_string(),
                        item_id: id.to_string(),
                    };
                    self.check_tables(
                        &key(&source_ws, &item.item_id),
                        &key(&target_ws, &old.item_id),
                    )
                    .await
                }
            };
            items.push(DeployItem {
                pair_is_guess: matches!(pair, Some((_, PairBasis::NameGuess))),
                source: item,
                target: overwritten,
                check,
            });
        }
        Ok(DeployReview {
            pipeline_id: pipeline_id.to_string(),
            source,
            target,
            items,
        })
    }

    /// Sends a deployment planned from `reviewed` when a new review gives the
    /// same result, and waits for it to end.
    pub async fn send_deployment(
        &self,
        write: ConfirmedWrite,
        reviewed: &DeployReview,
    ) -> Result<(), SendError> {
        let ids = reviewed
            .items
            .iter()
            .map(|i| i.source.item_id.clone())
            .collect();
        let now = self
            .review_deployment(
                &reviewed.pipeline_id,
                &reviewed.source.id,
                &reviewed.target.id,
                &ids,
            )
            .await;
        match now {
            Ok(now) if &now == reviewed => {}
            Err(DeployRefusal::Api(e)) => return Err(not_sent(e).into()),
            _ => return Err(SendError::ChangedSinceReview),
        }
        let sent = match self.send_write(write).await {
            Ok(reply) => deployment_result(reply.as_deref()),
            Err(e) => Err(e),
        };
        match sent {
            Err(ApiError::OperationFailed { message }) => {
                let reasons = self
                    .deployment_errors(&reviewed.pipeline_id, &reviewed.target.id)
                    .await;
                Err(ApiError::OperationFailed {
                    message: std::iter::once(message)
                        .chain(reasons)
                        .collect::<Vec<_>>()
                        .join("\n"),
                }
                .into())
            }
            other => Ok(other?),
        }
    }

    /// Why the newest deployment to a stage failed, one line for each item.
    /// The operation itself only says that it failed. A pipeline runs one
    /// deployment at a time, so the newest one is the one just sent. Empty
    /// when the reasons cannot be read.
    async fn deployment_errors(&self, pipeline_id: &str, target_stage: &str) -> Vec<String> {
        let url = format!(
            "{}/deploymentPipelines/{}/operations",
            self.base(),
            encode_path_segment(pipeline_id)
        );
        let newest = self
            .list_paged(url.clone(), |body| parse_page(body, |v| Ok(v.clone())))
            .await
            .ok()
            .and_then(|list: Listing<Value>| {
                list.items
                    .into_iter()
                    .filter(|o| json_str(o, "targetStageId").as_deref() == Some(target_stage))
                    // The times are ISO 8601 in UTC, so text order is time order.
                    .max_by_key(|o| json_str(o, "executionStartTime"))
            })
            .filter(|o| json_str(o, "status").as_deref() == Some("Failed"))
            .and_then(|o| json_str(&o, "id"));
        let Some(id) = newest else {
            return Vec::new();
        };
        let url = format!("{url}/{}", encode_path_segment(&id));
        match self.get_ok(&url).await {
            Ok(reply) => step_errors(&reply.body),
            Err(_) => Vec::new(),
        }
    }
}

/// `executionPlan.steps[]` of a deployment, as `item: reason`.
fn step_errors(body: &str) -> Vec<String> {
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    v.get("executionPlan")
        .and_then(|p| p.get("steps"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|step| {
            let message = non_empty(step.get("error").and_then(|e| json_str(e, "message")))?;
            let item = step
                .get("sourceAndTarget")
                .and_then(|i| json_str(i, "sourceItemDisplayName"))
                .unwrap_or_default();
            Some(format!("{item}: {}", short_reason(&message)))
        })
        .collect()
}

/// A 200 to Deploy Stage Content carries the deployment, which can have
/// failed or still be running.
fn deployment_result(body: Option<&str>) -> Result<(), ApiError> {
    let Some(v) = body.and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok()) else {
        return Ok(());
    };
    match json_str(&v, "status").as_deref() {
        None | Some("Succeeded") => Ok(()),
        Some("NotStarted" | "Running") => Err(ApiError::OperationPending {
            operation_id: non_empty(json_str(&v, "id")),
        }),
        Some(status) => Err(ApiError::OperationFailed {
            message: v
                .get("error")
                .and_then(|e| non_empty(json_str(e, "message")))
                .unwrap_or_else(|| format!("the deployment ended as {status}")),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rest::HttpReply;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};
    use crate::write_plan::Confirmation;
    use base64::Engine;

    fn definition(sql: &str) -> String {
        let payload = base64::engine::general_purpose::STANDARD.encode(sql);
        json!({"definition":{"parts":[
            {"path":"dbo/Tables/T.sql","payload":payload,"payloadType":"InlineBase64"}
        ]}})
        .to_string()
    }

    fn tenant(source_sql: &str, target_sql: &str) -> FakeTransport {
        let t = FakeTransport::default();
        t.route("/deploymentPipelines/p/deploy", vec![reply(200, "")]);
        t.route(
            "/stages/dev/items",
            vec![reply(
                200,
                r#"{"value":[
                  {"itemId":"w1","itemDisplayName":"DW","itemType":"Warehouse","targetItemId":"w2"},
                  {"itemId":"n1","itemDisplayName":"Clean","itemType":"Notebook"}]}"#,
            )],
        );
        t.route(
            "/stages/test/items",
            vec![reply(
                200,
                r#"{"value":[{"itemId":"w2","itemDisplayName":"DW","itemType":"Warehouse","sourceItemId":"w1"}]}"#,
            )],
        );
        t.route(
            "/deploymentPipelines/p/stages",
            vec![reply(
                200,
                r#"{"value":[
                  {"id":"dev","order":0,"displayName":"Dev","workspaceId":"a","workspaceName":"Sales Dev"},
                  {"id":"test","order":1,"displayName":"Test","workspaceId":"b","workspaceName":"Sales Test"}]}"#,
            )],
        );
        t.route("/items/w1/", vec![reply(200, &definition(source_sql))]);
        t.route("/items/w2/", vec![reply(200, &definition(target_sql))]);
        t
    }

    fn ids(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    const OLD: &str = "CREATE TABLE dbo.T (a int, b int)";

    #[test]
    fn a_lost_column_makes_the_deployment_high_risk() {
        let t = tenant("CREATE TABLE dbo.T (a int)", OLD);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let review = run(client.review_deployment("p", "dev", "test", &ids(&["w1"]))).unwrap();
        assert_eq!(review.risks().count(), 1);
        let plan = plan_deploy(&review, "note").unwrap();
        assert!(plan.needs_typed_target());
        assert_eq!(plan.target, "Sales Test");
        let body: serde_json::Value = serde_json::from_str(plan.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["items"],
            json!([{ "sourceItemId": "w1", "itemType": "Warehouse" }])
        );
    }

    #[test]
    fn an_item_that_cannot_be_read_is_not_called_safe() {
        let t = tenant(OLD, OLD);
        t.routes
            .borrow_mut()
            .retain(|(part, _)| part != "/items/w2/");
        t.route("/items/w2/", vec![reply(403, "{}")]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let review = run(client.review_deployment("p", "dev", "test", &ids(&["w1"]))).unwrap();
        assert!(review.has_unchecked());
        assert!(plan_deploy(&review, "").unwrap().needs_typed_target());
    }

    #[test]
    fn a_target_missing_from_its_listing_is_not_called_new() {
        let t = tenant(OLD, OLD);
        t.routes
            .borrow_mut()
            .retain(|(part, _)| part != "/stages/test/items");
        t.routes.borrow_mut().insert(
            0,
            (
                "/stages/test/items".into(),
                vec![reply(200, r#"{"value":[]}"#)].into(),
            ),
        );
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let review = run(client.review_deployment("p", "dev", "test", &ids(&["w1"]))).unwrap();
        assert!(review.has_unchecked());
        assert!(plan_deploy(&review, "").unwrap().needs_typed_target());
    }

    #[test]
    fn a_deployment_that_failed_or_still_runs_is_not_reported_as_done() {
        let send = |answer: HttpReply| {
            let t = tenant(OLD, OLD);
            t.routes
                .borrow_mut()
                .retain(|(part, _)| !part.ends_with("/deploy"));
            t.routes
                .borrow_mut()
                .insert(0, ("/p/deploy".into(), vec![answer].into()));
            let client = FabricClient::new(&t, &NoSleep, "tok");
            let review = run(client.review_deployment("p", "dev", "test", &ids(&["w1"]))).unwrap();
            let write = plan_deploy(&review, "")
                .unwrap()
                .confirm(&Confirmation::Accepted)
                .unwrap();
            run(client.send_deployment(write, &review))
        };
        assert_eq!(
            send(reply(200, r#"{"id":"d","status":"Succeeded"}"#)),
            Ok(())
        );
        assert_eq!(
            send(reply(200, r#"{"id":"d","status":"Running"}"#)),
            Err(SendError::Api(ApiError::OperationPending {
                operation_id: Some("d".into())
            }))
        );
        assert!(matches!(
            send(reply(200, r#"{"id":"d","status":"Failed"}"#)),
            Err(SendError::Api(ApiError::OperationFailed { .. }))
        ));
    }

    #[test]
    fn refuses_an_empty_selection_a_missing_item_and_a_backward_deployment() {
        let t = tenant(OLD, OLD);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let review = |from: &str, to: &str, items: &[&str]| {
            run(client.review_deployment("p", from, to, &ids(items))).err()
        };
        assert_eq!(
            review("dev", "test", &[]),
            Some(DeployRefusal::NothingSelected)
        );
        assert_eq!(
            review("dev", "test", &["w1", "gone"]),
            Some(DeployRefusal::ItemsGone(1))
        );
        assert_eq!(
            review("test", "dev", &["w2"]),
            Some(DeployRefusal::NotNextStage)
        );
    }

    #[test]
    fn a_failed_deployment_names_the_reason_of_each_item() {
        let t = tenant(OLD, OLD);
        t.routes
            .borrow_mut()
            .retain(|(part, _)| !part.ends_with("/deploy"));
        t.routes.borrow_mut().splice(
            0..0,
            [
                (
                    "/p/deploy".to_string(),
                    vec![reply(200, r#"{"id":"d","status":"Failed"}"#)].into(),
                ),
                (
                    "/p/operations/new".to_string(),
                    vec![reply(200, r#"{"status":"Failed","executionPlan":{"steps":[
                        {"status":"Succeeded","sourceAndTarget":{"sourceItemDisplayName":"Fine"}},
                        {"status":"Failed","sourceAndTarget":{"sourceItemDisplayName":"Sales"},
                         "error":{"message":"DataLoss: The column [note] is being dropped.\r\nScript execution error.  The executed script:\r\nIF EXISTS (SELECT 1)"}}]}}"#)]
                    .into(),
                ),
                (
                    "/p/operations".to_string(),
                    vec![reply(200, r#"{"value":[
                        {"id":"other","targetStageId":"dev","status":"Failed","executionStartTime":"2026-12-29T05:00:00"},
                        {"id":"old","targetStageId":"test","status":"Succeeded","executionStartTime":"2026-12-29T03:00:00"},
                        {"id":"new","targetStageId":"test","status":"Failed","executionStartTime":"2026-12-29T04:00:00"}]}"#)]
                    .into(),
                ),
            ],
        );
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let review = run(client.review_deployment("p", "dev", "test", &ids(&["w1"]))).unwrap();
        let write = plan_deploy(&review, "")
            .unwrap()
            .confirm(&Confirmation::Accepted)
            .unwrap();
        let Err(SendError::Api(ApiError::OperationFailed { message })) =
            run(client.send_deployment(write, &review))
        else {
            panic!("the deployment failed");
        };
        assert_eq!(
            message,
            "the deployment ended as Failed\nSales: DataLoss: The column [note] is being dropped. Script execution error."
        );
    }

    #[test]
    fn a_deployment_is_sent_only_when_a_second_review_agrees() {
        let t = tenant(OLD, OLD);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let review =
            run(client.review_deployment("p", "dev", "test", &ids(&["n1", "w1"]))).unwrap();
        let confirm = || {
            plan_deploy(&review, "")
                .unwrap()
                .confirm(&Confirmation::Accepted)
                .unwrap()
        };
        assert_eq!(run(client.send_deployment(confirm(), &review)), Ok(()));
        let deploys =
            |t: &FakeTransport| t.urls().iter().filter(|u| u.ends_with("/deploy")).count();
        assert_eq!(deploys(&t), 1);

        let mut stale = review.clone();
        stale.items[0].source.display_name = "Renamed".into();
        assert_eq!(
            run(client.send_deployment(confirm(), &stale)),
            Err(SendError::ChangedSinceReview)
        );
        assert_eq!(deploys(&t), 1);
    }
}
