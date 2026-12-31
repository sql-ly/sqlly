//! Domains, and what the workspace listing says beyond a name: its domain,
//! capacity region, workspace-specific API address and identity.
//!
//! - `GET /v1/domains` <https://learn.microsoft.com/en-us/rest/api/fabric/core/domains/list-domains>
//! - `GET /v1/workspaces` <https://learn.microsoft.com/en-us/rest/api/fabric/core/workspaces/list-workspaces>
//! - `GET /v1/workspaces/{id}` <https://learn.microsoft.com/en-us/rest/api/fabric/core/workspaces/get-workspace>

use std::collections::{BTreeMap, BTreeSet};

use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Page, Sleeper, encode_path_segment, json_str,
    non_empty, parse_page, required_str,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Domain {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
}

/// The identity Fabric manages for a workspace. IDs only; it has no secret
/// anyone could read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceIdentity {
    pub application_id: String,
    pub service_principal_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceDetail {
    pub id: String,
    pub name: String,
    pub domain_id: Option<String>,
    pub region: Option<String>,
    pub capacity_id: Option<String>,
    /// The workspace's own API address, which works over its private link.
    pub api_endpoint: Option<String>,
    pub dfs_endpoint: Option<String>,
    /// Only the single-workspace read returns it.
    pub identity: Option<WorkspaceIdentity>,
}

pub fn parse_domains_page(body: &str) -> Result<Page<Domain>, ApiError> {
    parse_page(body, |v| {
        Ok(Domain {
            id: required_str(v, "id")?,
            name: json_str(v, "displayName").unwrap_or_default(),
            parent_id: non_empty(json_str(v, "parentDomainId")),
        })
    })
}

fn detail(v: &serde_json::Value) -> Result<WorkspaceDetail, ApiError> {
    let identity = &v["workspaceIdentity"];
    Ok(WorkspaceDetail {
        id: required_str(v, "id")?,
        name: json_str(v, "displayName").unwrap_or_default(),
        domain_id: non_empty(json_str(v, "domainId")),
        region: non_empty(json_str(v, "capacityRegion")),
        capacity_id: non_empty(json_str(v, "capacityId")),
        api_endpoint: non_empty(json_str(v, "apiEndpoint")),
        dfs_endpoint: non_empty(json_str(&v["oneLakeEndpoints"], "dfsEndpoint")),
        identity: non_empty(json_str(identity, "applicationId")).map(|application_id| {
            WorkspaceIdentity {
                application_id,
                service_principal_id: non_empty(json_str(identity, "servicePrincipalId")),
            }
        }),
    })
}

pub fn parse_workspace_details_page(body: &str) -> Result<Page<WorkspaceDetail>, ApiError> {
    parse_page(body, detail)
}

pub fn parse_workspace_detail(body: &str) -> Result<WorkspaceDetail, ApiError> {
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("workspace is not JSON: {e}")))?;
    detail(&v)
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    pub async fn list_domains(&self) -> Result<Listing<Domain>, ApiError> {
        let url = format!("{}/domains", self.base());
        self.retry_throttled(|| self.list_paged(url.clone(), parse_domains_page))
            .await
    }

    pub async fn list_workspace_details(&self) -> Result<Listing<WorkspaceDetail>, ApiError> {
        let url = format!(
            "{}/workspaces?preferWorkspaceSpecificEndpoints=True",
            self.base()
        );
        self.retry_throttled(|| self.list_paged(url.clone(), parse_workspace_details_page))
            .await
    }

    pub async fn get_workspace_detail(&self, id: &str) -> Result<WorkspaceDetail, ApiError> {
        let url = format!(
            "{}/workspaces/{}?preferWorkspaceSpecificEndpoints=True",
            self.base(),
            encode_path_segment(id)
        );
        let reply = self.retry_throttled(|| self.get_ok(&url)).await?;
        parse_workspace_detail(&reply.body)
    }
}

/// Where a group of workspaces belongs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DomainName {
    /// `Parent / Child` for a subdomain.
    Named(String),
    /// Assigned to a domain the domain list does not include.
    Unlisted(String),
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomainGroup {
    pub domain: DomainName,
    pub workspaces: Vec<WorkspaceDetail>,
}

/// Workspaces under their domains, by name; those without a domain last.
pub fn group_by_domain(workspaces: &[WorkspaceDetail], domains: &[Domain]) -> Vec<DomainGroup> {
    let by_id: BTreeMap<&str, &Domain> = domains.iter().map(|d| (d.id.as_str(), d)).collect();
    let name = |id: &str| -> DomainName {
        let Some(d) = by_id.get(id) else {
            return DomainName::Unlisted(id.to_string());
        };
        // Domains nest one level, so one step up is the whole path.
        match d.parent_id.as_deref().and_then(|p| by_id.get(p)) {
            Some(parent) => DomainName::Named(format!("{} / {}", parent.name, d.name)),
            None => DomainName::Named(d.name.clone()),
        }
    };
    // Keyed by ID as well: two domains may share a name.
    let mut groups: BTreeMap<(DomainName, String), Vec<WorkspaceDetail>> = BTreeMap::new();
    for ws in workspaces {
        let id = ws.domain_id.clone().unwrap_or_default();
        let key = if id.is_empty() {
            DomainName::None
        } else {
            name(&id)
        };
        groups.entry((key, id)).or_default().push(ws.clone());
    }
    groups
        .into_iter()
        .map(|((domain, _), mut workspaces)| {
            workspaces.sort_by_key(|w| w.name.to_lowercase());
            DomainGroup { domain, workspaces }
        })
        .collect()
}

/// The distinct capacity regions, sorted. More than one means data read
/// from one workspace into another crosses regions.
pub fn regions(workspaces: &[WorkspaceDetail]) -> Vec<String> {
    workspaces
        .iter()
        .filter_map(|w| w.region.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};

    fn ws(id: &str, name: &str, domain: Option<&str>, region: Option<&str>) -> WorkspaceDetail {
        WorkspaceDetail {
            id: id.into(),
            name: name.into(),
            domain_id: domain.map(str::to_string),
            region: region.map(str::to_string),
            capacity_id: None,
            api_endpoint: None,
            dfs_endpoint: None,
            identity: None,
        }
    }

    // The sample response on Microsoft Learn.
    #[test]
    fn a_workspace_reads_its_identity_region_and_endpoints() {
        let body = r#"{"id":"cfafbeb1-8037-4d0c-896e-a46fb27ff227","displayName":"New workspace","type":"Workspace",
          "domainId":"d","capacityId":"c","workspaceIdentity":{"applicationId":"00a4a8f9","servicePrincipalId":"5ba4ae58"},
          "capacityRegion":"East US","oneLakeEndpoints":{"dfsEndpoint":"https://x.zcf.dfs.fabric.microsoft.com"},
          "apiEndpoint":"https://x.zcf.w.api.fabric.microsoft.com"}"#;
        let t = FakeTransport::new(vec![reply(200, body)]);
        let c = FabricClient::new(&t, &NoSleep, "tok");
        let d = run(c.get_workspace_detail("cfafbeb1")).unwrap();
        assert_eq!(d.region.as_deref(), Some("East US"));
        assert_eq!(d.identity.unwrap().application_id, "00a4a8f9");
        assert!(t.urls()[0].contains("preferWorkspaceSpecificEndpoints=True"));
    }

    #[test]
    fn paging_keeps_the_query_string() {
        let t = FakeTransport::new(vec![
            reply(200, r#"{"value":[{"id":"a"}],"continuationToken":"t"}"#),
            reply(200, r#"{"value":[{"id":"b"}]}"#),
        ]);
        let c = FabricClient::new(&t, &NoSleep, "tok");
        assert_eq!(run(c.list_workspace_details()).unwrap().items.len(), 2);
        assert!(t.urls()[1].ends_with("=True&continuationToken=t"));
    }

    #[test]
    fn groups_show_the_path_and_put_no_domain_last() {
        let domains = [
            Domain {
                id: "p".into(),
                name: "Retail".into(),
                parent_id: None,
            },
            Domain {
                id: "c".into(),
                name: "Sales".into(),
                parent_id: Some("p".into()),
            },
        ];
        let list = [
            ws("1", "b", None, Some("East US")),
            ws("2", "Zeta", Some("c"), Some("West US")),
            ws("3", "alpha", Some("c"), None),
            ws("4", "x", Some("gone"), Some("East US")),
        ];
        let g = group_by_domain(&list, &domains);
        let names: Vec<_> = g.iter().map(|g| g.domain.clone()).collect();
        assert_eq!(
            names,
            [
                DomainName::Named("Retail / Sales".into()),
                DomainName::Unlisted("gone".into()),
                DomainName::None
            ]
        );
        assert_eq!(g[0].workspaces[0].name, "alpha");
        assert_eq!(regions(&list), ["East US", "West US"]);
    }
}
