//! Every endpoint Fabric publishes for an item, with the engine it
//! recommends and the token audience of each (preview):
//! `GET https://onelake.table.fabric.microsoft.com/api/v2/{workspace}/{item}/endpoints`
//! <https://learn.microsoft.com/en-us/fabric/onelake/table-apis/endpoint-discovery-api>
//!
//! The call takes a OneLake (storage) token; a Fabric token is refused with
//! 401. Entries of a kind SQLLY does not know are kept and shown as they
//! came. Local MCP server commands in the reply are never read, let alone
//! run.

use crate::endpoint::{FABRIC_SQL_PORT, SqlEndpoint, is_trusted_sql_host, sql_host};
use crate::model::ResourceKey;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Sleeper, encode_path_segment, json_str, non_empty,
};

/// Host of the OneLake table APIs. It takes the same token as OneLake files.
pub const ONELAKE_TABLE_BASE: &str = "https://onelake.table.fabric.microsoft.com";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineEndpoint {
    /// `SQLConnectionString`, `Dfs`, `Delta`, `Livy`, … as sent.
    pub kind: String,
    pub address: String,
    pub audience: Option<String>,
    pub description: Option<String>,
    pub database: Option<String>,
    pub port: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Engine {
    pub name: String,
    pub description: Option<String>,
    pub recommended: bool,
    pub endpoints: Vec<EngineEndpoint>,
    /// Addresses of remote MCP servers.
    pub mcp_servers: Vec<EngineEndpoint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemEndpoints {
    pub item_name: String,
    pub item_type: String,
    pub schema_enabled: Option<bool>,
    pub default_schema: Option<String>,
    pub engines: Vec<Engine>,
}

impl ItemEndpoints {
    pub fn recommended(&self) -> Option<&Engine> {
        self.engines.iter().find(|e| e.recommended)
    }

    /// The SQL endpoint to connect to: the recommended engine's when it has
    /// one. Only hosts SQLLY signs in to are returned.
    pub fn sql(&self) -> Option<SqlEndpoint> {
        let mut engines: Vec<&Engine> = self.engines.iter().collect();
        engines.sort_by_key(|e| !e.recommended);
        engines
            .into_iter()
            .flat_map(|e| &e.endpoints)
            .filter(|e| e.kind.eq_ignore_ascii_case("SQLConnectionString"))
            .find_map(|e| {
                let (host, port) = sql_host(&e.address)?;
                is_trusted_sql_host(&host).then(|| SqlEndpoint {
                    host,
                    port: e
                        .port
                        .unwrap_or(if port == 0 { FABRIC_SQL_PORT } else { port }),
                    database: e.database.clone().unwrap_or_else(|| self.item_name.clone()),
                    endpoint_id: None,
                })
            })
    }
}

fn endpoint(v: &serde_json::Value, address: &str) -> Option<EngineEndpoint> {
    let props = &v["properties"];
    Some(EngineEndpoint {
        kind: json_str(v, "type")
            .or_else(|| json_str(v, "name"))
            .unwrap_or_default(),
        address: non_empty(json_str(v, address))?,
        audience: non_empty(json_str(&v["auth"], "audience")),
        description: non_empty(json_str(v, "description")),
        database: non_empty(json_str(props, "DatabaseName")),
        port: json_str(props, "Port").and_then(|p| p.trim().parse().ok()),
    })
}

fn list<'a>(v: &'a serde_json::Value, key: &str) -> &'a [serde_json::Value] {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default()
}

pub fn parse_item_endpoints(body: &str, item_id: &str) -> Result<ItemEndpoints, ApiError> {
    let root: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("endpoint reply is not JSON: {e}")))?;
    let items = list(&root, "items");
    // A reply can include child items, such as a lakehouse's SQL endpoint.
    let item = items
        .iter()
        .find(|i| json_str(i, "id").is_some_and(|id| id.eq_ignore_ascii_case(item_id)))
        .or(match items {
            [only] => Some(only),
            _ => None,
        })
        .ok_or_else(|| ApiError::InvalidResponse("the reply does not list the item".into()))?;
    Ok(ItemEndpoints {
        item_name: json_str(item, "name").unwrap_or_default(),
        item_type: json_str(item, "type").unwrap_or_default(),
        schema_enabled: item.get("isSchemaEnabled").and_then(|v| v.as_bool()),
        default_schema: non_empty(json_str(item, "defaultSchema")),
        engines: list(item, "engines")
            .iter()
            .map(|e| Engine {
                name: json_str(e, "name").unwrap_or_default(),
                description: non_empty(json_str(e, "description")),
                recommended: e.get("recommended").and_then(|v| v.as_bool()) == Some(true),
                endpoints: list(e, "endpoints")
                    .iter()
                    .filter_map(|v| endpoint(v, "data"))
                    .collect(),
                mcp_servers: list(e, "mcpServers")
                    .iter()
                    .filter_map(|v| endpoint(v, "url"))
                    .collect(),
            })
            .collect(),
    })
}

/// Reads the endpoints of `key`. `storage` is a client whose token is for
/// OneLake ([`crate::plane::Plane::OneLake`]); the request goes to
/// [`ONELAKE_TABLE_BASE`] whatever base the client has.
pub async fn get_item_endpoints<T, S>(
    storage: FabricClient<'_, T, S>,
    key: &ResourceKey,
) -> Result<ItemEndpoints, ApiError>
where
    T: FabricTransport + ?Sized,
    S: Sleeper + ?Sized,
{
    let client = FabricClient {
        base_url: ONELAKE_TABLE_BASE,
        ..storage
    };
    let url = format!(
        "{}/api/v2/{}/{}/endpoints",
        client.base(),
        encode_path_segment(&key.workspace_id),
        encode_path_segment(&key.item_id)
    );
    let reply = client.retry_throttled(|| client.get_ok(&url)).await?;
    parse_item_endpoints(&reply.body, &key.item_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plane::Plane;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};

    const BODY: &str = r#"{"workspace":{"id":"w","name":"Sales"},"items":[
      {"id":"child","name":"Gold","type":"SQLEndpoint","engines":[]},
      {"id":"LH","name":"Gold","type":"Lakehouse","isSchemaEnabled":true,"defaultSchema":"dbo","engines":[
        {"name":"Spark","recommended":false,"endpoints":[{"type":"Livy","data":"https://api.fabric.microsoft.com/livy","auth":{"audience":"https://api.fabric.microsoft.com"}}],
         "localMcpServers":[{"command":"rm"}]},
        {"name":"SQL","description":"T-SQL","recommended":true,
         "mcpServers":[{"name":"sql","url":"https://api.fabric.microsoft.com/mcp"}],
         "endpoints":[{"type":"SQLConnectionString","data":"abc.datawarehouse.fabric.microsoft.com",
           "auth":{"audience":"https://database.windows.net"},"properties":{"DatabaseName":"Gold","Port":"1433"}},
           {"type":"Future","data":""}]}]}]}"#;

    #[test]
    fn the_request_goes_to_the_table_host_with_the_given_token() {
        let t = FakeTransport::new(vec![reply(200, BODY)]);
        let c = FabricClient::for_plane(Plane::OneLake, &t, &NoSleep, "storage-token");
        let key = ResourceKey {
            workspace_id: "w".into(),
            item_id: "lh".into(),
        };
        let e = run(get_item_endpoints(c, &key)).unwrap();
        assert_eq!(
            t.urls(),
            ["https://onelake.table.fabric.microsoft.com/api/v2/w/lh/endpoints"]
        );
        assert_eq!(e.item_type, "Lakehouse");
        assert_eq!(e.recommended().unwrap().name, "SQL");
        assert_eq!(e.recommended().unwrap().mcp_servers.len(), 1);
        let sql = e.sql().unwrap();
        assert_eq!((sql.port, sql.database.as_str()), (1433, "Gold"));
        // An entry without an address is dropped, one of another kind kept.
        assert_eq!(e.engines[1].endpoints.len(), 1);
        assert_eq!(e.engines[0].endpoints[0].kind, "Livy");
    }

    #[test]
    fn a_host_outside_fabric_is_never_offered_for_sign_in() {
        let body = BODY.replace("abc.datawarehouse.fabric.microsoft.com", "abc.evil.example");
        assert_eq!(parse_item_endpoints(&body, "lh").unwrap().sql(), None);
    }

    #[test]
    fn a_reply_without_the_item_is_an_error() {
        assert!(parse_item_endpoints(BODY, "other").is_err());
        assert!(parse_item_endpoints("[]", "x").is_err());
    }
}
