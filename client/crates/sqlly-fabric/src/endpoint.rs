//! Where an item's data is queried: the SQL (TDS) endpoint of a warehouse,
//! lakehouse, SQL analytics endpoint, mirrored database or SQL database, and
//! the Kusto query URI of an eventhouse or KQL database.
//!
//! Every lookup is one read-only GET on the Fabric REST API:
//!
//! | Item | Call | Field |
//! |---|---|---|
//! | Lakehouse | `GET /workspaces/{ws}/lakehouses/{id}` | `properties.sqlEndpointProperties` |
//! | Mirrored database | `GET /workspaces/{ws}/mirroredDatabases/{id}` | `properties.sqlEndpointProperties` |
//! | Warehouse | `GET /workspaces/{ws}/warehouses/{id}` | `properties.connectionString` |
//! | Warehouse snapshot | `GET /workspaces/{ws}/warehouseSnapshots/{id}` | `properties.connectionString` |
//! | SQL analytics endpoint | `GET /workspaces/{ws}/sqlEndpoints/{id}/connectionString` | `connectionString` |
//! | SQL database | `GET /workspaces/{ws}/sqlDatabases/{id}` | `properties.serverFqdn`, `databaseName` |
//! | Eventhouse | `GET /workspaces/{ws}/eventhouses/{id}` | `properties.queryServiceUri` |
//! | KQL database | `GET /workspaces/{ws}/kqlDatabases/{id}` | `properties.queryServiceUri` |
//!
//! The SQL host is accepted only when it is a Fabric host
//! ([`is_trusted_sql_host`]), because the app signs in to it with the user's
//! Entra token. A lakehouse whose endpoint is still provisioning, or whose
//! provisioning failed, says so instead of yielding a host.

use crate::discover::access::{WriteSupport, is_warehouse_snapshot, write_support};
use crate::model::{Environment, Item, ItemType, Workspace};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Sleeper, encode_path_segment, https_authority,
};

/// TDS port of every Fabric SQL endpoint.
pub const FABRIC_SQL_PORT: u16 = 1433;

/// Host suffixes a Fabric SQL connection string may name. Warehouses and
/// SQL analytics endpoints answer on `*.datawarehouse.fabric.microsoft.com`
/// and SQL databases on `*.database.fabric.microsoft.com`; older workspaces
/// were served from `*.datawarehouse.pbidedicated.windows.net`.
const TRUSTED_SQL_SUFFIXES: [&str; 2] = [".fabric.microsoft.com", ".pbidedicated.windows.net"];

/// Host suffix of an eventhouse or KQL database query URI.
const TRUSTED_KUSTO_SUFFIX: &str = ".kusto.fabric.microsoft.com";

/// Which kind of endpoint an item type has, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointKind {
    Sql,
    Kusto,
}

pub fn endpoint_kind(item_type: &ItemType) -> Option<EndpointKind> {
    match item_type {
        ItemType::Lakehouse
        | ItemType::Warehouse
        | ItemType::SqlEndpoint
        | ItemType::SqlDatabase
        | ItemType::MirroredDatabase => Some(EndpointKind::Sql),
        ItemType::Eventhouse | ItemType::KqlDatabase => Some(EndpointKind::Kusto),
        other if is_warehouse_snapshot(other) => Some(EndpointKind::Sql),
        _ => None,
    }
}

/// A SQL (TDS) endpoint: the host and database a SQL tab connects to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlEndpoint {
    pub host: String,
    pub port: u16,
    pub database: String,
    /// The SQL analytics endpoint's own item ID, when the reply names it.
    pub endpoint_id: Option<String>,
}

/// A Kusto query endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KustoEndpoint {
    pub query_uri: String,
    /// The database to query. Known for a KQL database (its name); an
    /// eventhouse holds several, so it is `None` there.
    pub database: Option<String>,
}

/// What an endpoint lookup found. Failures of the call itself (403, 429,
/// network) stay [`ApiError`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointLookup {
    Sql(SqlEndpoint),
    Kusto(KustoEndpoint),
    /// The lakehouse's SQL analytics endpoint is still being provisioned.
    Provisioning,
    /// Fabric reports that provisioning the SQL analytics endpoint failed.
    ProvisioningFailed,
    /// The reply carries no endpoint address.
    Missing,
    /// The reply names a host outside Fabric; SQLLY does not sign in there.
    UntrustedHost(String),
    /// This item type has no SQL or Kusto endpoint.
    Unsupported,
}

/// The REST URL that reads `item`'s endpoint, or `None` for a type without
/// one.
pub fn endpoint_url(base: &str, item: &Item) -> Option<String> {
    let collection = match item.item_type {
        ItemType::Lakehouse => "lakehouses",
        ItemType::Warehouse => "warehouses",
        ItemType::SqlEndpoint => "sqlEndpoints",
        ItemType::SqlDatabase => "sqlDatabases",
        ItemType::MirroredDatabase => "mirroredDatabases",
        ItemType::Eventhouse => "eventhouses",
        ItemType::KqlDatabase => "kqlDatabases",
        ref other if is_warehouse_snapshot(other) => "warehouseSnapshots",
        _ => return None,
    };
    let mut url = format!(
        "{}/workspaces/{}/{collection}/{}",
        base.trim_end_matches('/'),
        encode_path_segment(&item.key.workspace_id),
        encode_path_segment(&item.key.item_id)
    );
    if item.item_type == ItemType::SqlEndpoint {
        url.push_str("/connectionString");
    }
    Some(url)
}

fn str_at<'a>(v: &'a serde_json::Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for key in path {
        cur = cur.get(*key)?;
    }
    cur.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// Interprets the reply body of [`endpoint_url`] for `item`.
pub fn parse_endpoint(item: &Item, body: &str) -> Result<EndpointLookup, ApiError> {
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("item properties are not JSON: {e}")))?;
    let name = item.display_name.clone();
    let sql = |raw: Option<&str>, database: String, endpoint_id: Option<String>| {
        let Some(raw) = raw else {
            return EndpointLookup::Missing;
        };
        match sql_host(raw) {
            Some((host, port)) if is_trusted_sql_host(&host) => EndpointLookup::Sql(SqlEndpoint {
                host,
                port,
                database,
                endpoint_id,
            }),
            Some((host, _)) => EndpointLookup::UntrustedHost(host),
            None => EndpointLookup::UntrustedHost(raw.to_string()),
        }
    };
    Ok(match item.item_type {
        ItemType::Lakehouse | ItemType::MirroredDatabase => {
            let props = &v["properties"]["sqlEndpointProperties"];
            if props.is_null() {
                return Ok(EndpointLookup::Missing);
            }
            match str_at(props, &["provisioningStatus"]) {
                Some("InProgress") => EndpointLookup::Provisioning,
                Some("Failed") => EndpointLookup::ProvisioningFailed,
                _ => sql(
                    str_at(props, &["connectionString"]),
                    name,
                    str_at(props, &["id"]).map(str::to_string),
                ),
            }
        }
        ItemType::Warehouse => sql(str_at(&v, &["properties", "connectionString"]), name, None),
        // The host is the warehouse's; only the snapshot's name selects it.
        ref other if is_warehouse_snapshot(other) => {
            sql(str_at(&v, &["properties", "connectionString"]), name, None)
        }
        ItemType::SqlEndpoint => sql(
            str_at(&v, &["connectionString"]),
            name,
            Some(item.key.item_id.clone()),
        ),
        ItemType::SqlDatabase => {
            let conn_str = str_at(&v, &["properties", "connectionString"]);
            let database = str_at(&v, &["properties", "databaseName"])
                .map(str::to_string)
                .or_else(|| conn_str.and_then(sql_database))
                .unwrap_or(name);
            let server = str_at(&v, &["properties", "serverFqdn"]).or(conn_str);
            sql(server, database, None)
        }
        ItemType::Eventhouse | ItemType::KqlDatabase => {
            match str_at(&v, &["properties", "queryServiceUri"]) {
                None => EndpointLookup::Missing,
                Some(uri) if is_trusted_kusto_uri(uri) => EndpointLookup::Kusto(KustoEndpoint {
                    query_uri: uri.trim_end_matches('/').to_string(),
                    database: (item.item_type == ItemType::KqlDatabase).then_some(name),
                }),
                Some(uri) => EndpointLookup::UntrustedHost(uri.to_string()),
            }
        }
        _ => EndpointLookup::Unsupported,
    })
}

/// The database name (`Initial Catalog` / `Database`) in an ADO.NET connection string.
pub fn sql_database(raw: &str) -> Option<String> {
    if !raw.contains('=') {
        return None;
    }
    raw.split(';').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim();
        (matches!(k.as_str(), "initial catalog" | "database") && !v.is_empty())
            .then(|| v.to_string())
    })
}

/// The host and port in a Fabric SQL connection string. Accepts a bare host
/// (`x.datawarehouse.fabric.microsoft.com`), `host,port`, a `tcp:` prefix,
/// and an ADO.NET string (`Data Source=host,1433;Initial Catalog=…`).
pub fn sql_host(raw: &str) -> Option<(String, u16)> {
    let raw = raw.trim();
    let server = if raw.contains('=') {
        raw.split(';').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            let k = k.trim().to_ascii_lowercase();
            matches!(
                k.as_str(),
                "data source" | "server" | "address" | "addr" | "network address"
            )
            .then(|| v.trim())
        })?
    } else {
        raw
    };
    let server = server
        .strip_prefix("tcp:")
        .or_else(|| server.strip_prefix("TCP:"))
        .unwrap_or(server)
        .trim();
    let (host, port) = match server.split_once(',') {
        Some((h, p)) => (h.trim(), p.trim().parse::<u16>().ok()?),
        None => (server, FABRIC_SQL_PORT),
    };
    is_dns_name(host).then(|| (host.to_ascii_lowercase(), port))
}

fn is_dns_name(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// True for a Fabric SQL host: a DNS name with at least one label in front
/// of `fabric.microsoft.com` or `pbidedicated.windows.net`. The app sends the
/// user's Entra token to this host, so nothing else is accepted.
pub fn is_trusted_sql_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    is_dns_name(&lower)
        && TRUSTED_SQL_SUFFIXES
            .iter()
            .any(|suffix| lower.strip_suffix(suffix).is_some_and(|p| !p.is_empty()))
}

/// True for `https://<label>….kusto.fabric.microsoft.com` with no userinfo,
/// port other than 443, or path beyond `/`.
pub fn is_trusted_kusto_uri(uri: &str) -> bool {
    let Some((host, tail)) = https_authority(uri) else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    tail.chars().all(|c| c == '/')
        && is_dns_name(&lower)
        && lower
            .strip_suffix(TRUSTED_KUSTO_SUFFIX)
            .is_some_and(|p| !p.is_empty())
}

/// Everything needed to find or save a SQL connection for an item's
/// endpoint. Pure data, so the app and other sections build connections the
/// same way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointConnectionSpec {
    /// Saved-connection name: `{item} · {workspace} (Fabric)`.
    pub name: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    /// The workspace's environment label, when it has one.
    pub environment: Option<Environment>,
    /// The item refuses every change (a warehouse snapshot), so the
    /// connection is saved as SELECT-only.
    pub read_only: bool,
}

/// The connection spec for `endpoint`, read from `item` in `workspace`. The
/// name says when the item is a SQL analytics endpoint or a snapshot, since
/// the host is the same as a warehouse's; the editor's Fabric checks read
/// "SQL endpoint" in the name.
pub fn connection_spec(
    item: &Item,
    workspace: Option<&Workspace>,
    endpoint: &SqlEndpoint,
) -> EndpointConnectionSpec {
    let kind = match write_support(&item.item_type) {
        Some(WriteSupport::TablesReadOnly) => "Fabric SQL endpoint",
        Some(WriteSupport::ReadOnly) => "Fabric snapshot",
        _ => "Fabric",
    };
    let name = match workspace {
        Some(ws) => format!("{} · {} ({kind})", item.display_name, ws.display_name),
        None => format!("{} ({kind})", item.display_name),
    };
    EndpointConnectionSpec {
        name,
        host: endpoint.host.clone(),
        port: endpoint.port,
        database: endpoint.database.clone(),
        environment: workspace.and_then(|w| w.environment).map(|l| l.environment),
        read_only: write_support(&item.item_type) == Some(WriteSupport::ReadOnly),
    }
}

/// The connection spec for a Kusto `endpoint` (eventhouse or KQL database),
/// read from `item` in `workspace`. `host` is the query URI and `port` 443;
/// `database` is empty for an eventhouse, which holds several.
pub fn kusto_connection_spec(
    item: &Item,
    workspace: Option<&Workspace>,
    endpoint: &KustoEndpoint,
) -> EndpointConnectionSpec {
    let name = match workspace {
        Some(ws) => format!("{} · {} (Fabric)", item.display_name, ws.display_name),
        None => format!("{} (Fabric)", item.display_name),
    };
    EndpointConnectionSpec {
        name,
        host: endpoint.query_uri.trim().trim_end_matches('/').to_string(),
        port: 443,
        database: endpoint.database.clone().unwrap_or_default(),
        environment: workspace.and_then(|w| w.environment).map(|l| l.environment),
        read_only: write_support(&item.item_type) == Some(WriteSupport::ReadOnly),
    }
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Reads `item`'s SQL or Kusto endpoint with one GET. A type without an
    /// endpoint returns [`EndpointLookup::Unsupported`] without a call.
    pub async fn get_endpoint(&self, item: &Item) -> Result<EndpointLookup, ApiError> {
        let Some(url) = endpoint_url(self.base(), item) else {
            return Ok(EndpointLookup::Unsupported);
        };
        let reply = self.get_ok(&url).await?;
        parse_endpoint(item, &reply.body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EnvironmentLabel, LabelSource, ResourceKey};
    use crate::rest::FABRIC_API_BASE;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};

    const WS: &str = "cfafbeb1-8037-4d0c-896e-a46fb27ff229";
    const ID: &str = "5b218778-e7a5-4d73-8187-f10824047715";
    const HOST: &str =
        "qvrmbuxie7we7glrekxgy6npqu-6xgyei3x2xiejip4iime6knh5m.datawarehouse.fabric.microsoft.com";

    fn item(api_type: &str, name: &str) -> Item {
        Item {
            key: ResourceKey {
                workspace_id: WS.into(),
                item_id: ID.into(),
            },
            item_type: ItemType::from_api(api_type),
            display_name: name.into(),
            description: None,
            folder_id: None,
        }
    }

    fn sql(host: &str, database: &str, endpoint_id: Option<&str>) -> EndpointLookup {
        EndpointLookup::Sql(SqlEndpoint {
            host: host.into(),
            port: 1433,
            database: database.into(),
            endpoint_id: endpoint_id.map(str::to_string),
        })
    }

    #[test]
    fn urls_follow_the_documented_routes() {
        let url = |t: &str| endpoint_url(FABRIC_API_BASE, &item(t, "x"));
        let prefix = format!("{FABRIC_API_BASE}/workspaces/{WS}");
        assert_eq!(url("Lakehouse"), Some(format!("{prefix}/lakehouses/{ID}")));
        assert_eq!(url("Warehouse"), Some(format!("{prefix}/warehouses/{ID}")));
        assert_eq!(
            url("SQLEndpoint"),
            Some(format!("{prefix}/sqlEndpoints/{ID}/connectionString"))
        );
        assert_eq!(
            url("SQLDatabase"),
            Some(format!("{prefix}/sqlDatabases/{ID}"))
        );
        assert_eq!(
            url("MirroredDatabase"),
            Some(format!("{prefix}/mirroredDatabases/{ID}"))
        );
        assert_eq!(
            url("Eventhouse"),
            Some(format!("{prefix}/eventhouses/{ID}"))
        );
        assert_eq!(
            url("KQLDatabase"),
            Some(format!("{prefix}/kqlDatabases/{ID}"))
        );
        assert_eq!(url("Notebook"), None);
        assert_eq!(url("Reflex"), None);
    }

    // Bodies below are the Microsoft Learn sample responses.
    #[test]
    fn lakehouse_reads_sql_endpoint_properties() {
        let body = format!(
            r#"{{"displayName":"Lakehouse_1","type":"Lakehouse","properties":{{
              "oneLakeTablesPath":"https://onelake.dfs.fabric.microsoft.com/a/b/Tables",
              "sqlEndpointProperties":{{"connectionString":"{HOST}",
              "id":"37dc8a41-dea9-465d-b528-3e95043b2356","provisioningStatus":"Success"}}}}}}"#
        );
        assert_eq!(
            parse_endpoint(&item("Lakehouse", "Lakehouse_1"), &body).unwrap(),
            sql(
                HOST,
                "Lakehouse_1",
                Some("37dc8a41-dea9-465d-b528-3e95043b2356")
            )
        );
    }

    #[test]
    fn lakehouse_provisioning_states_are_plain() {
        let body = |status: &str| {
            format!(
                r#"{{"properties":{{"sqlEndpointProperties":{{"connectionString":null,"id":null,"provisioningStatus":"{status}"}}}}}}"#
            )
        };
        let lh = item("Lakehouse", "L");
        assert_eq!(
            parse_endpoint(&lh, &body("InProgress")).unwrap(),
            EndpointLookup::Provisioning
        );
        assert_eq!(
            parse_endpoint(&lh, &body("Failed")).unwrap(),
            EndpointLookup::ProvisioningFailed
        );
        assert_eq!(
            parse_endpoint(&lh, r#"{"properties":{}}"#).unwrap(),
            EndpointLookup::Missing
        );
        // A future status with no address is missing, not a guess.
        assert_eq!(
            parse_endpoint(&lh, &body("Paused")).unwrap(),
            EndpointLookup::Missing
        );
    }

    #[test]
    fn warehouse_and_sql_endpoint_read_their_connection_string() {
        let wh = format!(
            r#"{{"properties":{{"connectionString":"{HOST}","collationType":"Latin1_General_100_BIN2_UTF8"}}}}"#
        );
        assert_eq!(
            parse_endpoint(&item("Warehouse", "Warehouse 1"), &wh).unwrap(),
            sql(HOST, "Warehouse 1", None)
        );
        let host = "qvrmbuxie7we7glrekxgy6npqu-6xgyei3x2xiejip4iime6knh5m-jh0bi.zcf.datawarehouse.fabric.microsoft.com";
        let ep = format!(r#"{{"connectionString":"{host}"}}"#);
        assert_eq!(
            parse_endpoint(&item("SQLEndpoint", "GoldLakehouse"), &ep).unwrap(),
            sql(host, "GoldLakehouse", Some(ID))
        );
    }

    #[test]
    fn sql_database_uses_server_fqdn_and_database_name() {
        let body = r#"{"properties":{
          "connectionString":"Data Source=fvzeldvqgvce3b2hxvbg4hnjqu-nowrtjcsie2e3ny6v4ojbd3esa.database.fabric.microsoft.com,1433;Initial Catalog=SQLDatabase1-45c6e7cf-89b1-4a69-b4e1-5495271c7e45;Encrypt=True",
          "databaseName":"SQLDatabase1-45c6e7cf-89b1-4a69-b4e1-5495271c7e45",
          "serverFqdn":"fvzeldvqgvce3b2hxvbg4hnjqu-nowrtjcsie2e3ny6v4ojbd3esa.database.fabric.microsoft.com,1433"}}"#;
        assert_eq!(
            parse_endpoint(&item("SQLDatabase", "SQLDatabase1"), body).unwrap(),
            sql(
                "fvzeldvqgvce3b2hxvbg4hnjqu-nowrtjcsie2e3ny6v4ojbd3esa.database.fabric.microsoft.com",
                "SQLDatabase1-45c6e7cf-89b1-4a69-b4e1-5495271c7e45",
                None
            )
        );
    }

    #[test]
    fn kusto_items_read_the_query_uri() {
        let body = r#"{"properties":{"parentEventhouseItemId":"6a437a7c-1a28-4fd0-a362-11308b94c79b",
          "queryServiceUri":"https://trd-f7k1b2rzuqrjmb3wpd.z5.kusto.fabric.microsoft.com",
          "ingestionServiceUri":"https://ingest-trd-f7k1b2rzuqrjmb3wpd.z5.kusto.fabric.microsoft.com",
          "databaseType":"ReadWrite"}}"#;
        let uri = "https://trd-f7k1b2rzuqrjmb3wpd.z5.kusto.fabric.microsoft.com";
        assert_eq!(
            parse_endpoint(&item("KQLDatabase", "KQLDatabase_1"), body).unwrap(),
            EndpointLookup::Kusto(KustoEndpoint {
                query_uri: uri.into(),
                database: Some("KQLDatabase_1".into()),
            })
        );
        assert_eq!(
            parse_endpoint(&item("Eventhouse", "Eventhouse_1"), body).unwrap(),
            EndpointLookup::Kusto(KustoEndpoint {
                query_uri: uri.into(),
                database: None,
            })
        );
        let evil = r#"{"properties":{"queryServiceUri":"https://kusto.fabric.microsoft.com.evil.example"}}"#;
        assert!(matches!(
            parse_endpoint(&item("Eventhouse", "E"), evil).unwrap(),
            EndpointLookup::UntrustedHost(_)
        ));
    }

    #[test]
    fn a_host_outside_fabric_is_refused() {
        for host in [
            "evil.example",
            "fabric.microsoft.com",
            "x.fabric.microsoft.com.evil.example",
            "x.datawarehouse.fabric.microsoft.com/../evil",
        ] {
            let body = format!(r#"{{"properties":{{"connectionString":"{host}"}}}}"#);
            assert!(
                matches!(
                    parse_endpoint(&item("Warehouse", "W"), &body).unwrap(),
                    EndpointLookup::UntrustedHost(_)
                ),
                "{host}"
            );
        }
    }

    #[test]
    fn sql_host_reads_every_documented_form() {
        assert_eq!(sql_host(HOST), Some((HOST.into(), 1433)));
        assert_eq!(
            sql_host("tcp:X.datawarehouse.fabric.microsoft.com,1444"),
            Some(("x.datawarehouse.fabric.microsoft.com".into(), 1444))
        );
        assert_eq!(
            sql_host("Server=tcp:a.database.fabric.microsoft.com,1433;Database=db"),
            Some(("a.database.fabric.microsoft.com".into(), 1433))
        );
        assert_eq!(sql_host("host,notaport"), None);
        assert_eq!(sql_host(""), None);
        assert_eq!(sql_host("a b.fabric.microsoft.com"), None);
    }

    #[test]
    fn trusted_hosts() {
        assert!(is_trusted_sql_host(HOST));
        assert!(is_trusted_sql_host(
            "abc.datawarehouse.pbidedicated.windows.net"
        ));
        assert!(!is_trusted_sql_host("fabric.microsoft.com"));
        assert!(!is_trusted_sql_host("abc.database.windows.net"));
        assert!(is_trusted_kusto_uri(
            "https://trd-abc.z5.kusto.fabric.microsoft.com/"
        ));
        assert!(!is_trusted_kusto_uri(
            "http://trd-abc.z5.kusto.fabric.microsoft.com"
        ));
        assert!(!is_trusted_kusto_uri(
            "https://user@trd-abc.z5.kusto.fabric.microsoft.com"
        ));
        assert!(!is_trusted_kusto_uri(
            "https://trd-abc.z5.kusto.fabric.microsoft.com/path"
        ));
        assert!(!is_trusted_kusto_uri("https://kusto.fabric.microsoft.com"));
    }

    #[test]
    fn connection_spec_names_item_and_workspace() {
        let ws = Workspace {
            id: WS.into(),
            display_name: "Sales [Prod]".into(),
            description: None,
            capacity_id: None,
            environment: Some(EnvironmentLabel {
                environment: Environment::Prod,
                source: LabelSource::WorkspaceName,
            }),
        };
        let wh = item("Warehouse", "SalesWarehouse");
        let ep = SqlEndpoint {
            host: HOST.into(),
            port: 1433,
            database: "SalesWarehouse".into(),
            endpoint_id: None,
        };
        let spec = connection_spec(&wh, Some(&ws), &ep);
        assert_eq!(spec.name, "SalesWarehouse · Sales [Prod] (Fabric)");
        assert_eq!(spec.environment, Some(Environment::Prod));
        assert_eq!(spec.host, HOST);
        assert_eq!(spec.database, "SalesWarehouse");
        let bare = connection_spec(&wh, None, &ep);
        assert_eq!(bare.name, "SalesWarehouse (Fabric)");
        assert_eq!(bare.environment, None);
    }

    #[test]
    fn kusto_connection_spec_uses_the_query_uri_on_443() {
        let kql = item("KQLDatabase", "Telemetry");
        let ep = KustoEndpoint {
            query_uri: "https://trd-abc.z1.kusto.fabric.microsoft.com/".into(),
            database: Some("Telemetry".into()),
        };
        let spec = kusto_connection_spec(&kql, None, &ep);
        assert_eq!(spec.name, "Telemetry (Fabric)");
        assert_eq!(spec.host, "https://trd-abc.z1.kusto.fabric.microsoft.com");
        assert_eq!(spec.port, 443);
        assert_eq!(spec.database, "Telemetry");
        // An eventhouse holds several databases: none is picked for it.
        let house = item("Eventhouse", "Ops");
        let ep = KustoEndpoint {
            query_uri: "https://trd-abc.z1.kusto.fabric.microsoft.com".into(),
            database: None,
        };
        assert_eq!(kusto_connection_spec(&house, None, &ep).database, "");
    }

    fn transport(status: u16, body: &str) -> FakeTransport {
        FakeTransport::always(reply(status, body))
    }

    #[test]
    fn client_reads_with_one_get_and_keeps_403() {
        let t = transport(
            200,
            &format!(r#"{{"properties":{{"connectionString":"{HOST}"}}}}"#),
        );
        let client = FabricClient::new(&t, &NoSleep, "token");
        let got = run(client.get_endpoint(&item("Warehouse", "W"))).unwrap();
        assert_eq!(got, sql(HOST, "W", None));
        let sent = t.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].method, crate::rest::Method::Get);

        let denied = transport(
            403,
            r#"{"errorCode":"InsufficientPrivileges","message":"no","requestId":"r-1"}"#,
        );
        let client = FabricClient::new(&denied, &NoSleep, "token");
        assert!(matches!(
            run(client.get_endpoint(&item("Lakehouse", "L"))),
            Err(ApiError::Forbidden { .. })
        ));
    }

    #[test]
    fn sample_tenant_exercises_every_endpoint_state() {
        let now = chrono::Utc::now();
        let tenant = crate::sample::sample_tenant(now);
        let mut seen = std::collections::BTreeSet::new();
        for item in &tenant.inventory.items {
            let got = crate::sample::sample_endpoint(&item.key);
            assert_eq!(
                got.is_some(),
                endpoint_kind(&item.item_type).is_some(),
                "{}",
                item.display_name
            );
            let label = match got {
                None => continue,
                Some(Ok(EndpointLookup::Sql(ep))) => {
                    assert!(is_trusted_sql_host(&ep.host));
                    "sql"
                }
                Some(Ok(EndpointLookup::Kusto(ep))) => {
                    assert!(is_trusted_kusto_uri(&ep.query_uri));
                    "kusto"
                }
                Some(Ok(EndpointLookup::Provisioning)) => "provisioning",
                Some(Ok(EndpointLookup::ProvisioningFailed)) => "failed",
                Some(Ok(other)) => panic!("unexpected sample state {other:?}"),
                Some(Err(ApiError::Forbidden { .. })) => "forbidden",
                Some(Err(ApiError::Throttled { .. })) => "throttled",
                Some(Err(other)) => panic!("unexpected sample error {other:?}"),
            };
            seen.insert(label);
        }
        assert_eq!(
            seen.into_iter().collect::<Vec<_>>(),
            [
                "failed",
                "forbidden",
                "kusto",
                "provisioning",
                "sql",
                "throttled"
            ]
        );
    }

    #[test]
    fn unsupported_types_make_no_call() {
        let t = transport(500, "");
        let client = FabricClient::new(&t, &NoSleep, "token");
        assert_eq!(
            run(client.get_endpoint(&item("Notebook", "N"))).unwrap(),
            EndpointLookup::Unsupported
        );
        assert!(t.sent.borrow().is_empty());
    }
}
