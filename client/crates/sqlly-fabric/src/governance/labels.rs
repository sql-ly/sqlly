//! Sensitivity labels on items, and the domains workspaces belong to.
//!
//! Fabric sends a label's ID and never its name. Its absence is reported as
//! "not returned", because the reference does not promise the field for
//! every item type.
//!
//! - `GET /v1/workspaces/{id}/items`: `sensitivityLabel.id`; Viewer role.
//! - `GET /v1/workspaces/{id}`: `domainId`; Viewer role.
//! - `GET /v1/admin/domains` and `/v1/admin/domains/{id}/workspaces`: Fabric
//!   administrators; 25 requests a minute each.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::CallFailure;
use super::security::Layer;
use crate::model::{FactSource, Inventory, Item, ItemType, ResourceKey};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Page, Sleeper, encode_path_segment, json_str,
    non_empty, parse_items_page, parse_page, required_str,
};

/// Domains whose workspaces one load asks for; the service allows 25 such
/// requests a minute.
pub const DOMAIN_BUDGET: usize = 20;
/// Workspaces one load reads. Each takes two requests.
pub const WORKSPACE_BUDGET: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelledItem {
    pub key: ResourceKey,
    pub name: String,
    pub item_type: ItemType,
    /// The label's ID; `None` when the service sent none.
    pub label_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceLabels {
    pub id: String,
    pub name: String,
    pub items: Layer<Vec<LabelledItem>>,
    /// The domain's ID; `Ready(None)` when the workspace is in no domain.
    pub domain: Layer<Option<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Domain {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub parent_id: Option<String>,
    /// Label new items in the domain get by default.
    pub default_label_id: Option<String>,
    /// Every workspace in it, including ones the caller cannot open.
    pub workspaces: Layer<Vec<(String, String)>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelReport {
    pub workspaces: Vec<WorkspaceLabels>,
    /// Whether the workspace list behind the report was read in full.
    pub workspaces_whole: bool,
    /// Administrators only.
    pub domains: Layer<Vec<Domain>>,
    pub source: FactSource,
    pub observed_at: DateTime<Utc>,
}

/// One domain as the view shows it: from the admin list, or known only by
/// the ID a workspace carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomainRow {
    pub id: String,
    /// `None` when only the ID is known.
    pub name: Option<String>,
    pub parent: Option<String>,
    pub default_label_id: Option<String>,
    /// Workspaces in it, and whether that count is known to be whole.
    pub workspaces: Vec<String>,
    pub workspaces_whole: bool,
    /// Items read in those workspaces, and how many carried a label.
    pub items: usize,
    pub labelled: usize,
}

impl LabelReport {
    /// Items read, across all workspaces.
    pub fn items(&self) -> impl Iterator<Item = (&WorkspaceLabels, &LabelledItem)> {
        self.workspaces.iter().flat_map(|w| {
            w.items
                .ready()
                .into_iter()
                .flatten()
                .map(move |item| (w, item))
        })
    }

    /// Distinct label IDs with the number of items carrying each.
    pub fn label_counts(&self) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for id in self.items().filter_map(|(_, i)| i.label_id.as_ref()) {
            *out.entry(id.to_lowercase()).or_insert(0) += 1;
        }
        out
    }

    /// True when a workspace is missing, or its items or domain could not
    /// be read.
    pub fn is_partial(&self) -> bool {
        !self.workspaces_whole
            || self.workspaces.iter().any(|w| {
                !matches!(w.items, Layer::Ready { complete: true, .. })
                    || !matches!(w.domain, Layer::Ready { .. })
            })
    }

    pub fn domain_rows(&self) -> Vec<DomainRow> {
        let known = self.domains.ready().map(Vec::as_slice).unwrap_or_default();
        let mut rows: Vec<DomainRow> = known
            .iter()
            .map(|d| DomainRow {
                id: d.id.clone(),
                name: Some(d.name.clone()),
                parent: d.parent_id.as_ref().map(|p| {
                    known
                        .iter()
                        .find(|k| k.id.eq_ignore_ascii_case(p))
                        .map_or_else(|| p.clone(), |k| k.name.clone())
                }),
                default_label_id: d.default_label_id.clone(),
                workspaces: d
                    .workspaces
                    .ready()
                    .into_iter()
                    .flatten()
                    .map(|(_, name)| name.clone())
                    .collect(),
                workspaces_whole: matches!(d.workspaces, Layer::Ready { complete: true, .. }),
                items: 0,
                labelled: 0,
            })
            .collect();
        for w in &self.workspaces {
            let Some(id) = w.domain.ready().and_then(|d| d.as_ref()) else {
                continue;
            };
            let ix = match rows.iter().position(|r| r.id.eq_ignore_ascii_case(id)) {
                Some(ix) => ix,
                None => {
                    rows.push(DomainRow {
                        id: id.clone(),
                        name: None,
                        parent: None,
                        default_label_id: None,
                        workspaces: Vec::new(),
                        workspaces_whole: false,
                        items: 0,
                        labelled: 0,
                    });
                    rows.len() - 1
                }
            };
            let row = &mut rows[ix];
            if !row.workspaces.contains(&w.name) {
                row.workspaces.push(w.name.clone());
            }
            for item in w.items.ready().into_iter().flatten() {
                row.items += 1;
                row.labelled += usize::from(item.label_id.is_some());
            }
        }
        rows
    }
}

pub fn parse_labelled_items(
    body: &str,
    workspace_id: &str,
) -> Result<Page<LabelledItem>, ApiError> {
    let page = parse_items_page(body, workspace_id)?;
    let labels = parse_page(body, |v| {
        Ok(non_empty(
            v.get("sensitivityLabel").and_then(|l| json_str(l, "id")),
        ))
    })?;
    Ok(Page {
        items: page
            .items
            .into_iter()
            .zip(labels.items)
            .map(|(i, label_id): (Item, _)| LabelledItem {
                key: i.key,
                name: i.display_name,
                item_type: i.item_type,
                label_id,
            })
            .collect(),
        continuation_token: page.continuation_token,
        continuation_uri: page.continuation_uri,
    })
}

/// `GET /admin/domains` answers `{domains:[…]}`, not the usual `value`.
pub fn parse_domains(body: &str) -> Result<Vec<Domain>, ApiError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("domains are not JSON: {e}")))?;
    root.get("domains")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("no `domains` array".into()))?
        .iter()
        .map(|v| {
            Ok(Domain {
                id: required_str(v, "id")?,
                name: required_str(v, "displayName")?,
                description: non_empty(json_str(v, "description")),
                parent_id: non_empty(json_str(v, "parentDomainId")),
                default_label_id: non_empty(json_str(v, "defaultLabelId")),
                workspaces: Layer::NotRead,
            })
        })
        .collect()
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Labels and domains for the loaded workspaces. A throttled reply ends
    /// the sweep it happened in and leaves the rest unread. `admin` also
    /// reads the tenant's domains.
    pub async fn load_labels(
        &self,
        inventory: &Inventory,
        admin: bool,
        now: DateTime<Utc>,
    ) -> LabelReport {
        let mut workspaces = Vec::new();
        let mut throttled = false;
        for (ix, w) in inventory.workspaces.iter().enumerate() {
            let (items, domain) = if throttled || ix >= WORKSPACE_BUDGET {
                (Layer::NotRead, Layer::NotRead)
            } else {
                let url = format!("{}/workspaces/{}", self.base(), encode_path_segment(&w.id));
                let items = self
                    .list_explained(format!("{url}/items"), |body| {
                        parse_labelled_items(body, &w.id)
                    })
                    .await;
                throttled |= is_throttled(&items);
                let domain = self.workspace_domain(&url).await;
                throttled |= is_throttled(&domain);
                (
                    items.into(),
                    match domain {
                        Ok(value) => Layer::Ready {
                            value,
                            complete: true,
                        },
                        Err(e) => Layer::Failed(e.access_failure()),
                    },
                )
            };
            workspaces.push(WorkspaceLabels {
                id: w.id.clone(),
                name: w.display_name.clone(),
                items,
                domain,
            });
        }
        LabelReport {
            workspaces,
            workspaces_whole: inventory.complete,
            domains: if admin {
                self.load_domains().await
            } else {
                Layer::NotRead
            },
            source: FactSource::FabricRest,
            observed_at: now,
        }
    }

    async fn workspace_domain(&self, url: &str) -> Result<Option<String>, CallFailure> {
        let reply = self.get_explained(url).await?;
        serde_json::from_str::<Value>(&reply.body)
            .map(|v| non_empty(json_str(&v, "domainId")))
            .map_err(|e| {
                CallFailure::local(
                    ApiError::InvalidResponse(format!("workspace is not JSON: {e}")),
                    url,
                )
            })
    }

    async fn load_domains(&self) -> Layer<Vec<Domain>> {
        let base = format!("{}/admin/domains", self.base());
        let mut domains = match self.get_explained(&base).await {
            Err(e) => return Layer::Failed(e.access_failure()),
            Ok(reply) => match parse_domains(&reply.body) {
                Ok(d) => d,
                Err(e) => return Layer::Failed((&e).into()),
            },
        };
        for d in domains.iter_mut().take(DOMAIN_BUDGET) {
            let read = self
                .list_explained(
                    format!("{base}/{}/workspaces", encode_path_segment(&d.id)),
                    |body| {
                        parse_page(body, |v| {
                            let id = required_str(v, "id")?;
                            let name =
                                non_empty(json_str(v, "displayName")).unwrap_or_else(|| id.clone());
                            Ok((id, name))
                        })
                    },
                )
                .await;
            let stop = is_throttled(&read);
            d.workspaces = read.into();
            if stop {
                break;
            }
        }
        Layer::Ready {
            value: domains,
            complete: true,
        }
    }
}

fn is_throttled<R>(result: &Result<R, CallFailure>) -> bool {
    matches!(
        result,
        Err(CallFailure {
            error: ApiError::Throttled { .. },
            ..
        })
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Workspace;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};

    fn inventory() -> Inventory {
        let mut inv = crate::sample::sample_inventory(DateTime::UNIX_EPOCH);
        inv.workspaces = inv
            .workspaces
            .into_iter()
            .take(1)
            .map(|w| Workspace {
                id: "w1".into(),
                ..w
            })
            .collect();
        inv.complete = true;
        inv
    }

    #[test]
    fn labels_and_domains_are_joined() {
        let transport = FakeTransport::default();
        transport.route(
            "/w1/items",
            vec![reply(
                200,
                r#"{"value":[
                  {"id":"a","type":"Report","displayName":"R","sensitivityLabel":{"id":"L1"}},
                  {"id":"b","type":"Notebook","displayName":"N"}]}"#,
            )],
        );
        transport.route(
            "/d1/workspaces",
            vec![reply(
                200,
                r#"{"value":[{"id":"w9","displayName":"Hidden"}]}"#,
            )],
        );
        transport.route(
            "/admin/domains",
            vec![reply(
                200,
                r#"{"domains":[{"id":"d0","displayName":"Company"},
                    {"id":"d1","displayName":"Sales","parentDomainId":"d0","defaultLabelId":"L1"}]}"#,
            )],
        );
        transport.route("/workspaces/w1", vec![reply(200, r#"{"domainId":"D1"}"#)]);
        let client = FabricClient::new(&transport, &NoSleep, "t");
        let report = run(client.load_labels(&inventory(), true, DateTime::UNIX_EPOCH));
        assert!(!report.is_partial());
        let cut = LabelReport {
            workspaces_whole: false,
            ..report.clone()
        };
        assert!(cut.is_partial());
        let sheets = crate::governance::export::label_sheets(&cut);
        assert!(
            sheets
                .iter()
                .all(|s| s.notes.iter().any(|n| n.contains("workspace list")))
        );
        assert_eq!(report.label_counts().get("l1"), Some(&1));
        let rows = report.domain_rows();
        let sales = rows.iter().find(|r| r.id == "d1").unwrap();
        assert_eq!(sales.parent.as_deref(), Some("Company"));
        assert_eq!(sales.workspaces.len(), 2, "hidden workspaces count too");
        assert_eq!((sales.items, sales.labelled), (2, 1));
    }

    #[test]
    fn without_admin_rights_the_domain_is_known_by_id() {
        let transport = FakeTransport::default();
        transport.route("/items", vec![reply(200, r#"{"value":[]}"#)]);
        transport.route("/admin/domains", vec![reply(403, r#"{"errorCode":"X"}"#)]);
        transport.route("/workspaces/w1", vec![reply(200, r#"{"domainId":"d1"}"#)]);
        let client = FabricClient::new(&transport, &NoSleep, "t");
        let report = run(client.load_labels(&inventory(), true, DateTime::UNIX_EPOCH));
        assert!(matches!(report.domains, Layer::Failed(_)));
        let rows = report.domain_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, None);
        assert!(!rows[0].workspaces_whole);
    }

    #[test]
    fn a_reply_without_domains_is_an_error() {
        assert!(parse_domains(r#"{"value":[]}"#).is_err());
    }
}
