//! Warehouse snapshots: read-only views of a warehouse as of a point in time.
//! `GET /v1/workspaces/{id}/warehouseSnapshots`
//! <https://learn.microsoft.com/en-us/rest/api/fabric/warehousesnapshot/items/list-warehouse-snapshots>
//!
//! A snapshot answers on the same host as its warehouse; only the database
//! name tells them apart, so the snapshot's own name must be in the
//! connection.

use chrono::{DateTime, Utc};

use super::access::WAREHOUSE_SNAPSHOT;
use crate::model::{Item, ItemType, ResourceKey};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Page, Sleeper, encode_path_segment, json_str,
    non_empty, parse_page, parse_utc, required_str,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarehouseSnapshot {
    pub key: ResourceKey,
    pub name: String,
    pub description: Option<String>,
    pub parent_warehouse_id: Option<String>,
    /// The moment the snapshot shows. It can be rolled forward in place.
    pub as_of: Option<DateTime<Utc>>,
}

impl WarehouseSnapshot {
    pub fn item(&self) -> Item {
        Item {
            key: self.key.clone(),
            item_type: ItemType::Other(WAREHOUSE_SNAPSHOT.into()),
            display_name: self.name.clone(),
            description: self.description.clone(),
            folder_id: None,
        }
    }
}

pub fn parse_snapshots_page(
    body: &str,
    workspace_id: &str,
) -> Result<Page<WarehouseSnapshot>, ApiError> {
    parse_page(body, |v| {
        let props = &v["properties"];
        Ok(WarehouseSnapshot {
            key: ResourceKey {
                workspace_id: non_empty(json_str(v, "workspaceId"))
                    .unwrap_or_else(|| workspace_id.to_string()),
                item_id: required_str(v, "id")?,
            },
            name: json_str(v, "displayName").unwrap_or_default(),
            description: non_empty(json_str(v, "description")),
            parent_warehouse_id: non_empty(json_str(props, "parentWarehouseId")),
            as_of: parse_utc(props, "snapshotDateTime"),
        })
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    pub async fn list_warehouse_snapshots(
        &self,
        workspace_id: &str,
    ) -> Result<Listing<WarehouseSnapshot>, ApiError> {
        let url = format!(
            "{}/workspaces/{}/warehouseSnapshots",
            self.base(),
            encode_path_segment(workspace_id)
        );
        self.retry_throttled(|| {
            self.list_paged(url.clone(), move |body| {
                parse_snapshots_page(body, workspace_id)
            })
        })
        .await
    }

    /// The snapshots of each `(workspace ID, name)`, at most `concurrency`
    /// at a time, in the order given and with the name beside each answer.
    pub async fn list_snapshots_of(
        &self,
        workspaces: Vec<(String, String)>,
        concurrency: usize,
    ) -> Vec<(String, Result<Listing<WarehouseSnapshot>, ApiError>)> {
        use futures::stream::{FuturesUnordered, StreamExt};
        let read = |index: usize, (id, name): (String, String)| async move {
            (index, name, self.list_warehouse_snapshots(&id).await)
        };
        let mut waiting = workspaces.into_iter().enumerate();
        let mut running = FuturesUnordered::new();
        let mut done = Vec::new();
        for (index, workspace) in waiting.by_ref().take(concurrency.max(1)) {
            running.push(read(index, workspace));
        }
        while let Some(answer) = running.next().await {
            done.push(answer);
            if let Some((index, workspace)) = waiting.next() {
                running.push(read(index, workspace));
            }
        }
        done.sort_by_key(|(index, _, _)| *index);
        done.into_iter()
            .map(|(_, name, result)| (name, result))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::{EndpointKind, EndpointLookup, endpoint_kind, parse_endpoint};
    use crate::test_support::{FakeTransport, NoSleep, reply, run};

    const BODY: &str = r#"{"value":[{"id":"s1","displayName":"Month end","description":"","type":"WarehouseSnapshot","workspaceId":"w1",
      "properties":{"connectionString":"x.datawarehouse.fabric.microsoft.com","parentWarehouseId":"wh","snapshotDateTime":"2026-11-30T00:00:00Z"}}]}"#;

    #[test]
    fn snapshots_name_their_warehouse_and_moment() {
        let t = FakeTransport::new(vec![reply(200, BODY)]);
        let c = FabricClient::new(&t, &NoSleep, "tok");
        let l = run(c.list_warehouse_snapshots("w1")).unwrap();
        assert!(l.complete);
        let s = &l.items[0];
        assert_eq!(s.parent_warehouse_id.as_deref(), Some("wh"));
        assert_eq!(s.as_of.unwrap().to_rfc3339(), "2026-11-30T00:00:00+00:00");
        assert!(t.urls()[0].ends_with("/workspaces/w1/warehouseSnapshots"));
    }

    #[test]
    fn one_unreadable_workspace_does_not_hide_the_others() {
        let t = FakeTransport::new(vec![
            reply(
                403,
                r#"{"errorCode":"InsufficientPrivileges","message":"no"}"#,
            ),
            reply(200, BODY),
        ]);
        let c = FabricClient::new(&t, &NoSleep, "tok");
        let all = run(c.list_snapshots_of(
            vec![("w0".into(), "Ops".into()), ("w1".into(), "Sales".into())],
            1,
        ));
        assert_eq!(all[0].0, "Ops");
        assert!(all[0].1.is_err());
        assert_eq!(all[1].1.as_ref().unwrap().items.len(), 1);
    }

    #[test]
    fn a_snapshot_connects_by_its_own_name() {
        let item = parse_snapshots_page(BODY, "w1").unwrap().items[0].item();
        assert_eq!(endpoint_kind(&item.item_type), Some(EndpointKind::Sql));
        let one = r#"{"id":"s1","properties":{"connectionString":"x.datawarehouse.fabric.microsoft.com"}}"#;
        let EndpointLookup::Sql(ep) = parse_endpoint(&item, one).unwrap() else {
            panic!("expected a SQL endpoint");
        };
        assert_eq!(ep.database, "Month end");
    }
}
