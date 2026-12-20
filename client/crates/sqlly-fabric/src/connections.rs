//! Connections and gateways the signed-in identity can see, and which loaded
//! item definitions name each connection's ID.
//!
//! Only descriptive fields are read: name, type, path, connectivity, gateway,
//! credential type, privacy level and IDs. The API returns no secrets, and
//! the credential details SQLLY keeps are the credential *type* and the
//! single sign-on and encryption settings; nothing here logs them.
//!
//! Endpoints (Microsoft Learn, Fabric REST v1):
//! - `GET /connections`: connections the caller has permission for;
//!   delegated scope Connection.Read.All.
//! - `GET /gateways`: gateways the caller has permission for; delegated
//!   scope Gateway.Read.All.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::access::Fetched;
use crate::definition::DecodedDefinition;
use crate::model::{FactSource, Item, ResourceKey, Support, documented_support};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Page, Sleeper, json_str, non_empty,
    parse_page, required_str,
};

/// How a connection reaches its source, grouped the way people ask about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ConnectivityGroup {
    Cloud,
    OnPremisesGateway,
    VirtualNetwork,
    /// `Automatic`, `None`, or a value added after this build.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub id: String,
    pub display_name: Option<String>,
    /// The `connectivityType` value, verbatim (`ShareableCloud`, …).
    pub connectivity: String,
    pub gateway_id: Option<String>,
    /// `connectionDetails.type` (`SQL`, `Web`, …).
    pub connection_type: Option<String>,
    /// `connectionDetails.path` with any query string removed.
    pub path: Option<String>,
    /// `credentialDetails.credentialType` (`Basic`, `OAuth2`, …). Never a secret.
    pub credential_type: Option<String>,
    pub privacy_level: Option<String>,
    /// The caller's role on the connection, when it has one.
    pub my_role: Option<String>,
}

impl Connection {
    pub fn connectivity_group(&self) -> ConnectivityGroup {
        match self.connectivity.as_str() {
            "ShareableCloud" | "PersonalCloud" => ConnectivityGroup::Cloud,
            "OnPremisesGateway" | "OnPremisesGatewayPersonal" => {
                ConnectivityGroup::OnPremisesGateway
            }
            "VirtualNetworkGateway" | "StreamingVirtualNetworkGateway" => {
                ConnectivityGroup::VirtualNetwork
            }
            _ => ConnectivityGroup::Other,
        }
    }

    /// Cloud connections carry a virtual gateway ID that is not a gateway
    /// anyone manages; only gateway connections name a real one.
    pub fn uses_gateway(&self) -> bool {
        matches!(
            self.connectivity_group(),
            ConnectivityGroup::OnPremisesGateway | ConnectivityGroup::VirtualNetwork
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gateway {
    pub id: String,
    /// Personal gateways have no display name.
    pub display_name: Option<String>,
    /// `OnPremises`, `OnPremisesPersonal`, `VirtualNetwork`, …
    pub gateway_type: String,
    pub version: Option<String>,
    /// `None` when the service does not report it (never shown as 0).
    pub member_count: Option<u64>,
    pub capacity_id: Option<String>,
    /// `resource group / virtual network / subnet` for VNet gateways.
    pub virtual_network: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionsReport {
    pub connections: Fetched<Vec<Connection>>,
    pub gateways: Fetched<Vec<Gateway>>,
    pub source: FactSource,
    pub observed_at: DateTime<Utc>,
}

impl ConnectionsReport {
    pub fn gateway(&self, id: &str) -> Option<&Gateway> {
        self.gateways
            .ready()?
            .iter()
            .find(|g| g.id.eq_ignore_ascii_case(id))
    }
}

fn without_query(path: String) -> String {
    match path.find('?') {
        Some(i) => path[..i].to_string(),
        None => path,
    }
}

/// `GET /connections` body: `{value:[{id, displayName, connectivityType, gatewayId, connectionDetails:{type, path}, privacyLevel, credentialDetails:{credentialType, …}, myRole}], …}`.
pub fn parse_connections_page(body: &str) -> Result<Page<Connection>, ApiError> {
    parse_page(body, |v| {
        let details = v.get("connectionDetails");
        let credential = v.get("credentialDetails");
        Ok(Connection {
            id: required_str(v, "id")?,
            display_name: non_empty(json_str(v, "displayName")),
            connectivity: json_str(v, "connectivityType").unwrap_or_default(),
            gateway_id: non_empty(json_str(v, "gatewayId")),
            connection_type: non_empty(details.and_then(|d| json_str(d, "type"))),
            path: non_empty(details.and_then(|d| json_str(d, "path")).map(without_query)),
            credential_type: non_empty(credential.and_then(|c| json_str(c, "credentialType"))),
            privacy_level: non_empty(json_str(v, "privacyLevel")),
            my_role: non_empty(json_str(v, "myRole")),
        })
    })
}

/// `GET /gateways` body: `{value:[{id, type, displayName, version, numberOfMemberGateways, capacityId, virtualNetworkAzureResource:{…}}], …}`.
/// The public key is not read.
pub fn parse_gateways_page(body: &str) -> Result<Page<Gateway>, ApiError> {
    parse_page(body, |v| {
        let vnet = v.get("virtualNetworkAzureResource").map(|r| {
            ["resourceGroupName", "virtualNetworkName", "subnetName"]
                .iter()
                .filter_map(|k| non_empty(json_str(r, k)))
                .collect::<Vec<_>>()
                .join(" / ")
        });
        Ok(Gateway {
            id: required_str(v, "id")?,
            display_name: non_empty(json_str(v, "displayName")),
            gateway_type: json_str(v, "type").unwrap_or_default(),
            version: non_empty(json_str(v, "version")),
            member_count: v.get("numberOfMemberGateways").and_then(Value::as_u64),
            capacity_id: non_empty(json_str(v, "capacityId")),
            virtual_network: non_empty(vnet),
        })
    })
}

/// An item whose definition names a connection's ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionUse {
    pub connection_id: String,
    pub item: ResourceKey,
    /// The definition part the ID was found in.
    pub part_path: String,
}

/// How many definitions "Used by" looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsageCoverage {
    pub checked: usize,
    /// Items whose definition can be read (documented as supported), plus
    /// any other item a definition was read for.
    pub total: usize,
}

/// For each connection, the items whose loaded definition names its ID in a
/// text part (whole-token, case-insensitive; the first part per item).
/// Names are never matched: a connection called "Sales" says nothing.
pub fn connection_usage(
    connections: &[Connection],
    definitions: &[(ResourceKey, &DecodedDefinition)],
) -> Vec<ConnectionUse> {
    let mut by_guid: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    let mut searched: Vec<(usize, String)> = Vec::new();
    for (ix, c) in connections.iter().enumerate() {
        let needle = c.id.trim().to_ascii_lowercase();
        if needle.len() < 8 {
            continue;
        }
        if crate::cross_env::is_guid(&needle) {
            by_guid.entry(needle).or_default().push(ix);
        } else {
            searched.push((ix, needle));
        }
    }

    let mut out = Vec::new();
    for (owner, definition) in definitions {
        let mut first_part: std::collections::BTreeMap<usize, &str> =
            std::collections::BTreeMap::new();
        for part in &definition.parts {
            let Some(text) = part.text.as_deref() else {
                continue;
            };
            for (_, id) in crate::cross_env::guids_in(text) {
                for &ix in by_guid.get(&id).map_or(&[][..], Vec::as_slice) {
                    first_part.entry(ix).or_insert(&part.path);
                }
            }
            if !searched.is_empty() {
                let lower = text.to_ascii_lowercase();
                for (ix, needle) in &searched {
                    if !first_part.contains_key(ix) && crate::lineage::contains_id(&lower, needle) {
                        first_part.insert(*ix, &part.path);
                    }
                }
            }
        }
        for (ix, path) in first_part {
            out.push(ConnectionUse {
                connection_id: connections[ix].id.clone(),
                item: owner.clone(),
                part_path: path.to_string(),
            });
        }
    }
    out.sort_by(|a, b| {
        (a.connection_id.as_str(), &a.item).cmp(&(b.connection_id.as_str(), &b.item))
    });
    out
}

pub fn usage_coverage(
    items: &[Item],
    definitions: &[(ResourceKey, &DecodedDefinition)],
) -> UsageCoverage {
    let readable = items
        .iter()
        .filter(|i| {
            documented_support(&i.item_type, crate::model::Operation::ReadDefinition)
                == Support::Supported
                || definitions.iter().any(|(k, _)| k == &i.key)
        })
        .count();
    UsageCoverage {
        checked: definitions.len().min(readable),
        total: readable,
    }
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    pub async fn list_connections(&self) -> Result<Listing<Connection>, ApiError> {
        let url = format!("{}/connections", self.base());
        self.list_paged(url, parse_connections_page).await
    }

    pub async fn list_gateways(&self) -> Result<Listing<Gateway>, ApiError> {
        let url = format!("{}/gateways", self.base());
        self.list_paged(url, parse_gateways_page).await
    }

    /// Both listings; each fails on its own.
    pub async fn load_connections(&self, now: DateTime<Utc>) -> ConnectionsReport {
        let connections = Fetched::from_result(self.list_connections().await);
        let gateways = Fetched::from_result(self.list_gateways().await);
        ConnectionsReport {
            connections,
            gateways,
            source: FactSource::FabricRest,
            observed_at: now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedPart, PartKind};
    use crate::model::ItemType;

    const CONNECTIONS: &str = r#"{"value":[
      {"id":"6952a7b2-aea3-414f-9d85-6c0fe5d34539","displayName":"Web","gatewayId":"8f72eea3-d989-4a5a-aeed-02b3aaa2ddd0","connectivityType":"ShareableCloud",
       "connectionDetails":{"type":"Web","path":"https://www.contoso.example/feed?sig=abc"},"privacyLevel":"Public",
       "credentialDetails":{"credentialType":"Anonymous","singleSignOnType":"None","connectionEncryption":"NotEncrypted","skipTestConnection":false},"myRole":"Owner"},
      {"id":"f6a39b76-9816-4e4b-b93a-f42e405017b7","displayName":"Sales SQL","gatewayId":"58376c10-5f61-4024-887e-748df4beae45","connectivityType":"OnPremisesGateway",
       "connectionDetails":{"type":"SQL","path":"contoso.database.windows.net;sales"},"privacyLevel":"Organizational",
       "credentialDetails":{"credentialType":"Basic"}}
    ]}"#;

    #[test]
    fn connections_parse_without_secrets_or_query_strings() {
        let c = parse_connections_page(CONNECTIONS).unwrap().items;
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].connectivity_group(), ConnectivityGroup::Cloud);
        assert!(!c[0].uses_gateway());
        assert_eq!(
            c[0].path.as_deref(),
            Some("https://www.contoso.example/feed")
        );
        assert_eq!(c[0].credential_type.as_deref(), Some("Anonymous"));
        assert_eq!(c[0].my_role.as_deref(), Some("Owner"));
        assert_eq!(
            c[1].connectivity_group(),
            ConnectivityGroup::OnPremisesGateway
        );
        assert!(c[1].uses_gateway());
        assert_eq!(c[1].my_role, None);
        let dump = format!("{c:?}");
        assert!(!dump.contains("sig=abc"));
    }

    #[test]
    fn gateways_report_unknown_members_as_none() {
        let body = r#"{"value":[
          {"id":"g1","type":"OnPremises","displayName":"HQ","version":"3000.1.1","numberOfMemberGateways":2,"publicKey":{"exponent":"AQAB","modulus":"x"}},
          {"id":"g2","type":"OnPremisesPersonal","version":"3000.1.1"},
          {"id":"g3","type":"VirtualNetwork","displayName":"VNet","capacityId":"cap","virtualNetworkAzureResource":{"subscriptionId":"s","resourceGroupName":"rg","virtualNetworkName":"vnet","subnetName":"sub"}}
        ]}"#;
        let g = parse_gateways_page(body).unwrap().items;
        assert_eq!(g[0].member_count, Some(2));
        assert_eq!(g[1].member_count, None);
        assert_eq!(g[1].display_name, None);
        assert_eq!(g[2].virtual_network.as_deref(), Some("rg / vnet / sub"));
        assert!(!format!("{g:?}").contains("AQAB"));
    }

    fn def(text: &str) -> DecodedDefinition {
        DecodedDefinition {
            format: None,
            parts: vec![DecodedPart {
                path: "pipeline-content.json".into(),
                kind: PartKind::Json,
                bytes: text.as_bytes().to_vec(),
                sha256: String::new(),
                text: Some(text.into()),
            }],
            rejected: Vec::new(),
        }
    }

    fn key(id: &str) -> ResourceKey {
        ResourceKey {
            workspace_id: "w".into(),
            item_id: id.into(),
        }
    }

    #[test]
    fn usage_matches_whole_ids_case_insensitively_never_names() {
        let c = parse_connections_page(CONNECTIONS).unwrap().items;
        let uses_sql = def(
            r#"{"externalReferences":{"connection":"F6A39B76-9816-4E4B-B93A-F42E405017B7"},"name":"Web"}"#,
        );
        let longer = def(r#"{"x":"f6a39b76-9816-4e4b-b93a-f42e405017b7ff"}"#);
        let defs = vec![(key("p1"), &uses_sql), (key("p2"), &longer)];
        let uses = connection_usage(&c, &defs);
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].item, key("p1"));
        assert_eq!(uses[0].part_path, "pipeline-content.json");
    }

    #[test]
    fn coverage_counts_readable_items() {
        let item = |id: &str, t: &str| Item {
            key: key(id),
            item_type: ItemType::from_api(t),
            display_name: id.into(),
            description: None,
            folder_id: None,
        };
        let items = vec![
            item("p1", "DataPipeline"),
            item("p2", "Notebook"),
            item("wh", "Warehouse"),
        ];
        let d = def("{}");
        let cov = usage_coverage(&items, &[(key("p1"), &d)]);
        assert_eq!(
            cov,
            UsageCoverage {
                checked: 1,
                total: 2
            }
        );
    }
}
