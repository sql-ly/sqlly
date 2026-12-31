//! Tenant-wide search over the OneLake catalog:
//! `POST /v1/catalog/search` (preview).
//! <https://learn.microsoft.com/en-us/rest/api/fabric/core/catalog/search>
//!
//! It finds what the signed-in identity can see in any workspace, which the
//! workspace listing cannot do without reading every workspace.

use serde_json::json;

use crate::model::{Item, ItemType, ResourceKey};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Method, Sleeper, classify, json_str, non_empty,
    required_str,
};

/// Workspace IDs one filter may name.
pub const MAX_WORKSPACES: usize = 12;
/// Results per page; the service's own default.
const PAGE_SIZE: u32 = 50;

/// Item types SQLLY can open a query tab on, by API name.
pub const CONNECTABLE_TYPES: [&str; 8] = [
    "Lakehouse",
    "Warehouse",
    "SQLEndpoint",
    "SQLDatabase",
    "MirroredDatabase",
    "WarehouseSnapshot",
    "Eventhouse",
    "KQLDatabase",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogQuery {
    pub text: String,
    /// API type names; empty searches every type.
    pub item_types: Vec<String>,
    pub workspace_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryProblem {
    Empty,
    TooManyWorkspaces,
    /// A type or workspace ID with characters a filter cannot carry.
    BadFilterValue(String),
}

impl std::fmt::Display for QueryProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueryProblem::Empty => write!(f, "type something to search for"),
            QueryProblem::TooManyWorkspaces => {
                write!(f, "a search can name at most {MAX_WORKSPACES} workspaces")
            }
            QueryProblem::BadFilterValue(v) => write!(f, "`{v}` cannot be used in a filter"),
        }
    }
}

fn any_of(property: &str, values: &[String]) -> Result<Option<String>, QueryProblem> {
    if values.is_empty() {
        return Ok(None);
    }
    let mut terms = Vec::with_capacity(values.len());
    for v in values {
        // Types and IDs are plain words. Refusing the rest keeps quotes out
        // of the filter instead of guessing how the service escapes them.
        let plain = !v.is_empty()
            && v.len() <= 50
            && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !plain {
            return Err(QueryProblem::BadFilterValue(v.clone()));
        }
        terms.push(format!("{property} eq '{v}'"));
    }
    Ok(Some(format!("({})", terms.join(" or "))))
}

impl CatalogQuery {
    /// The request body of the first page.
    pub fn body(&self) -> Result<String, QueryProblem> {
        let text = self.text.trim();
        if text.is_empty() {
            return Err(QueryProblem::Empty);
        }
        if self.workspace_ids.len() > MAX_WORKSPACES {
            return Err(QueryProblem::TooManyWorkspaces);
        }
        let filter: Vec<String> = [
            any_of("Type", &self.item_types)?,
            any_of("Hierarchy/Workspace/Id", &self.workspace_ids)?,
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut body = json!({ "search": text, "pageSize": PAGE_SIZE });
        if !filter.is_empty() {
            body["filter"] = filter.join(" and ").into();
        }
        Ok(body.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogRef {
    pub id: String,
    pub name: String,
    pub item_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogHit {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// API type name, such as `Lakehouse` or `Table`.
    pub item_type: String,
    /// `FabricItem`, `Workspace`, `WorkspaceApp` or `Object`.
    pub entry_type: String,
    pub workspace: Option<CatalogRef>,
    /// The item an object (a table, a view) is in.
    pub parent: Option<CatalogRef>,
    pub endorsement: Option<String>,
    pub sensitivity_label: Option<String>,
}

impl CatalogHit {
    /// The item to connect to: the result itself, or the item a table is
    /// in. `None` for workspaces, apps and results without a workspace.
    pub fn item(&self) -> Option<Item> {
        let workspace_id = self.workspace.as_ref()?.id.clone();
        let (id, name, item_type) = match self.entry_type.as_str() {
            "FabricItem" => (self.id.clone(), self.name.clone(), self.item_type.clone()),
            "Object" => {
                let p = self.parent.as_ref()?;
                (p.id.clone(), p.name.clone(), p.item_type.clone()?)
            }
            _ => return None,
        };
        Some(Item {
            key: ResourceKey {
                workspace_id,
                item_id: id,
            },
            item_type: ItemType::from_api(&item_type),
            display_name: name,
            description: None,
            folder_id: None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogResult {
    pub hits: Vec<CatalogHit>,
    /// False when more results exist than were read.
    pub complete: bool,
    /// The service's own estimate, made before it checks permissions, so it
    /// can be higher than what is returned.
    pub approx_total: Option<u64>,
}

struct CatalogPage {
    hits: Vec<CatalogHit>,
    continuation: Option<String>,
    approx_total: Option<u64>,
}

fn parse_page(body: &str) -> Result<CatalogPage, ApiError> {
    let root: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("search reply is not JSON: {e}")))?;
    let values = root
        .get("value")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ApiError::InvalidResponse("search reply has no `value` array".into()))?;
    let reference = |v: &serde_json::Value| -> Option<CatalogRef> {
        Some(CatalogRef {
            id: non_empty(json_str(v, "id"))?,
            name: json_str(v, "displayName").unwrap_or_default(),
            item_type: non_empty(json_str(v, "type")),
        })
    };
    let hits = values
        .iter()
        .map(|v| {
            let h = &v["hierarchy"];
            Ok(CatalogHit {
                id: required_str(v, "id")?,
                name: json_str(v, "displayName").unwrap_or_default(),
                description: non_empty(json_str(v, "description")),
                item_type: json_str(v, "type").unwrap_or_default(),
                entry_type: json_str(v, "catalogEntryType").unwrap_or_default(),
                workspace: reference(&h["workspace"]),
                parent: reference(&h["item"]),
                endorsement: non_empty(json_str(&v["endorsement"], "status"))
                    .filter(|s| s != "None"),
                sensitivity_label: non_empty(json_str(&v["sensitivityLabel"], "displayName")),
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(CatalogPage {
        hits,
        continuation: non_empty(json_str(&root, "continuationToken")),
        approx_total: root.get("@search.approxCount").and_then(|v| v.as_u64()),
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Searches the catalog and reads pages until `max_hits` results. The
    /// call only reads, so a throttled page is asked for again after its
    /// Retry-After.
    pub async fn search_catalog(
        &self,
        query: &CatalogQuery,
        max_hits: usize,
    ) -> Result<CatalogResult, ApiError> {
        let first = query.body().map_err(|p| ApiError::Unsupported {
            error_code: "InvalidSearch".into(),
            message: p.to_string(),
        })?;
        let url = format!("{}/catalog/search", self.base());
        let mut hits = Vec::new();
        let mut approx_total = None;
        let mut body = first;
        for _ in 0..self.limits.max_pages {
            let page = self
                .retry_throttled(|| async {
                    let reply = self
                        .send_with(Method::Post, &url, Some(body.clone()))
                        .await?;
                    classify(&reply)?;
                    parse_page(&reply.body)
                })
                .await?;
            approx_total = approx_total.or(page.approx_total);
            hits.extend(page.hits);
            let Some(token) = page.continuation else {
                let complete = hits.len() <= max_hits;
                hits.truncate(max_hits);
                return Ok(CatalogResult {
                    hits,
                    complete,
                    approx_total,
                });
            };
            if hits.len() >= max_hits {
                break;
            }
            // Search, filter and highlight may not be sent along with it.
            body = json!({ "continuationToken": token }).to_string();
        }
        hits.truncate(max_hits);
        Ok(CatalogResult {
            hits,
            complete: false,
            approx_total,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeSleeper, FakeTransport, NoSleep, reply, reply_h, run};

    const PAGE_1: &str = r#"{"value":[
      {"id":"i1","type":"Lakehouse","catalogEntryType":"FabricItem","displayName":"Gold","description":"",
       "hierarchy":{"workspace":{"id":"w1","displayName":"Sales"}},
       "endorsement":{"status":"Certified"},"sensitivityLabel":{"displayName":"Confidential"}},
      {"id":"dbo/orders","type":"Table","catalogEntryType":"Object","displayName":"orders",
       "hierarchy":{"workspace":{"id":"w1","displayName":"Sales"},"item":{"id":"i1","displayName":"Gold","type":"Lakehouse"}}}
    ],"continuationToken":"next","@search.approxCount":9}"#;
    const PAGE_2: &str = r#"{"value":[{"id":"w2","type":"Workspace","catalogEntryType":"Workspace","displayName":"Ops"}]}"#;

    fn query(text: &str) -> CatalogQuery {
        CatalogQuery {
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_filter_uses_the_documented_properties() {
        let q = CatalogQuery {
            text: " sales ".into(),
            item_types: vec!["Lakehouse".into(), "Warehouse".into()],
            workspace_ids: vec!["w-1".into()],
        };
        let v: serde_json::Value = serde_json::from_str(&q.body().unwrap()).unwrap();
        assert_eq!(v["search"], "sales");
        assert_eq!(v["pageSize"], 50);
        assert_eq!(
            v["filter"],
            "(Type eq 'Lakehouse' or Type eq 'Warehouse') and (Hierarchy/Workspace/Id eq 'w-1')"
        );
        assert!(!query("x").body().unwrap().contains("filter"));
    }

    #[test]
    fn a_query_that_cannot_be_sent_is_refused_before_the_call() {
        assert_eq!(query("  ").body(), Err(QueryProblem::Empty));
        let mut q = query("x");
        q.item_types = vec!["a' or 'b".into()];
        assert!(matches!(q.body(), Err(QueryProblem::BadFilterValue(_))));
        let mut q = query("x");
        q.workspace_ids = vec!["w".into(); 13];
        assert_eq!(q.body(), Err(QueryProblem::TooManyWorkspaces));
        let t = FakeTransport::new(vec![]);
        let c = FabricClient::new(&t, &NoSleep, "tok");
        assert!(run(c.search_catalog(&query(""), 10)).is_err());
        assert!(t.requests().is_empty());
    }

    #[test]
    fn pages_follow_the_token_alone() {
        let t = FakeTransport::new(vec![reply(200, PAGE_1), reply(200, PAGE_2)]);
        let c = FabricClient::new(&t, &NoSleep, "tok");
        let r = run(c.search_catalog(&query("sales"), 100)).unwrap();
        assert_eq!(r.hits.len(), 3);
        assert!(r.complete);
        assert_eq!(r.approx_total, Some(9));
        let sent = t.requests();
        assert_eq!(sent[1].method, Method::Post);
        assert_eq!(
            sent[1].body.as_deref(),
            Some(r#"{"continuationToken":"next"}"#)
        );
        // A table connects through the lakehouse it is in.
        assert_eq!(r.hits[1].item().unwrap().key.item_id, "i1");
        assert_eq!(r.hits[0].item().unwrap().item_type, ItemType::Lakehouse);
        assert_eq!(r.hits[0].description, None);
        assert_eq!(r.hits[2].item(), None);
    }

    #[test]
    fn stopping_early_is_reported_as_partial() {
        let t = FakeTransport::new(vec![reply(200, PAGE_1)]);
        let c = FabricClient::new(&t, &NoSleep, "tok");
        let r = run(c.search_catalog(&query("sales"), 2)).unwrap();
        assert_eq!((r.hits.len(), r.complete), (2, false));
    }

    #[test]
    fn a_throttled_search_waits_and_repeats() {
        let t = FakeTransport::new(vec![
            reply_h(429, &[("Retry-After", "7")], "{}"),
            reply(200, PAGE_2),
        ]);
        let sleeper = FakeSleeper::default();
        let c = FabricClient::new(&t, &sleeper, "tok");
        assert_eq!(
            run(c.search_catalog(&query("ops"), 10)).unwrap().hits.len(),
            1
        );
        assert_eq!(*sleeper.slept.borrow(), vec![7]);
    }
}
