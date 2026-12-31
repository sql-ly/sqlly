//! Azure Data Explorer / Fabric KQL cluster addresses.
//!
//! A Kusto connection is a cluster URI (`https://help.kusto.windows.net`)
//! plus a database. Microsoft Entra tokens are minted for the cluster's own
//! audience and sent as a bearer header, so the address decides where a
//! credential goes: [`KustoEndpoint::parse`] accepts only genuine Kusto
//! service hosts over HTTPS (public, Fabric and the national clouds), plus
//! the Kusto emulator on this machine or a private network, which is never
//! sent a token. Every
//! consumer (the driver, the token minting, the connection editor's inline
//! validation) reads the address through this one parser.

use std::fmt;

use crate::kusto_monitor::{MonitorAddress, MonitorApi, monitor_host};

/// Host-name suffixes of Microsoft's Kusto service endpoints.
pub const KUSTO_HOST_SUFFIXES: &[&str] = &[
    ".kusto.windows.net",
    ".kustomfa.windows.net",
    ".kusto.fabric.microsoft.com",
    ".kusto.data.microsoft.com",
    ".kusto.chinacloudapi.cn",
    ".kusto.usgovcloudapi.net",
    ".kusto.azuresynapse.net",
    ".kustomfa.chinacloudapi.cn",
    ".kusto.azuresynapse.azure.cn",
    ".kustomfa.usgovcloudapi.net",
    ".kusto.fabric.microsoft.us",
    ".kusto.core.eaglex.ic.gov",
    ".kustomfa.core.eaglex.ic.gov",
    ".kusto.core.microsoft.scloud",
    ".kustomfa.core.microsoft.scloud",
    ".kusto.sovcloud-api.fr",
    ".kustomfa.sovcloud-api.fr",
    ".kusto.fabric.sovcloud-api.fr",
    ".kusto.sovcloud-api.de",
    ".kustomfa.sovcloud-api.de",
    ".kusto.fabric.sovcloud-api.de",
    ".kusto.sovcloud-api.sg",
    ".kustomfa.sovcloud-api.sg",
];

/// The Microsoft cloud a cluster lives in. It decides which login service
/// may be asked for a token; the pairs come from the Kusto SDK's own list
/// (`wellKnownKustoEndpoints.json` in Azure/azure-kusto-python).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KustoCloud {
    Public,
    UsGovernment,
    China,
    UsNat,
    UsSec,
    France,
    Germany,
    Singapore,
}

impl KustoCloud {
    pub const ALL: [KustoCloud; 8] = [
        KustoCloud::Public,
        KustoCloud::UsGovernment,
        KustoCloud::China,
        KustoCloud::UsNat,
        KustoCloud::UsSec,
        KustoCloud::France,
        KustoCloud::Germany,
        KustoCloud::Singapore,
    ];

    /// The cloud of a trusted Kusto host. Only meaningful for hosts
    /// [`is_kusto_host`] accepts.
    fn of_host(host: &str) -> KustoCloud {
        // An Azure Monitor name does not end like its cloud's clusters do,
        // but the audience its tokens are for does.
        let host =
            monitor_host(host).map_or(host, |entry| entry.audience.trim_start_matches("https://"));
        for (suffix, cloud) in [
            (".loganalytics.us", KustoCloud::UsGovernment),
            (".usgovcloudapi.net", KustoCloud::UsGovernment),
            (".kusto.fabric.microsoft.us", KustoCloud::UsGovernment),
            (".chinacloudapi.cn", KustoCloud::China),
            (".azuresynapse.azure.cn", KustoCloud::China),
            (".eaglex.ic.gov", KustoCloud::UsNat),
            (".microsoft.scloud", KustoCloud::UsSec),
            (".sovcloud-api.fr", KustoCloud::France),
            (".sovcloud-api.de", KustoCloud::Germany),
            (".sovcloud-api.sg", KustoCloud::Singapore),
        ] {
            if host.ends_with(suffix) {
                return cloud;
            }
        }
        KustoCloud::Public
    }

    /// The Microsoft Entra login service of this cloud, no trailing slash.
    pub fn login_authority(self) -> &'static str {
        match self {
            KustoCloud::Public => "https://login.microsoftonline.com",
            KustoCloud::UsGovernment => "https://login.microsoftonline.us",
            KustoCloud::China => "https://login.partner.microsoftonline.cn",
            KustoCloud::UsNat => "https://login.microsoftonline.eaglex.ic.gov",
            KustoCloud::UsSec => "https://login.microsoftonline.microsoft.scloud",
            KustoCloud::France => "https://login.sovcloud-identity.fr",
            KustoCloud::Germany => "https://login.sovcloud-identity.de",
            KustoCloud::Singapore => "https://login.sovcloud-identity.sg",
        }
    }

    /// The Azure Resource Manager host of this cloud, for the clouds whose
    /// host Microsoft documents. A management token goes there and nowhere
    /// else.
    pub fn management_host(self) -> Option<&'static str> {
        match self {
            KustoCloud::Public => Some("management.azure.com"),
            KustoCloud::UsGovernment => Some("management.usgovcloudapi.net"),
            KustoCloud::China => Some("management.chinacloudapi.cn"),
            _ => None,
        }
    }

    /// The name `az cloud set --name` knows this cloud by, for the clouds
    /// the Azure CLI documents.
    pub fn azure_cli_name(self) -> Option<&'static str> {
        match self {
            KustoCloud::Public => Some("AzureCloud"),
            KustoCloud::UsGovernment => Some("AzureUSGovernment"),
            KustoCloud::China => Some("AzureChinaCloud"),
            _ => None,
        }
    }
}

/// What kind of Kusto service an address belongs to, as far as the address
/// itself tells. A free cluster has an ordinary cluster address, so it is
/// [`KustoClusterKind::Cluster`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KustoClusterKind {
    Cluster,
    FabricEventhouse,
    SynapsePool,
    Emulator,
    /// Log Analytics or Application Insights: no cluster, whichever protocol
    /// the address speaks.
    AzureMonitor,
    ResourceGraph,
}

/// Microsoft's published limits of a free cluster
/// (learn.microsoft.com/azure/data-explorer/start-for-free).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreeClusterLimits {
    pub storage_gb: u32,
    pub databases: u32,
    pub tables_per_database: u32,
    pub columns_per_table: u32,
    pub materialized_views_per_database: u32,
}

pub const FREE_CLUSTER_LIMITS: FreeClusterLimits = FreeClusterLimits {
    storage_gb: 100,
    databases: 10,
    tables_per_database: 100,
    columns_per_table: 200,
    materialized_views_per_database: 5,
};

/// Who the cluster says is signed in: the answer of
/// `current_principal_details()`
/// (learn.microsoft.com/kusto/query/current-principal-details-function).
/// A part it left out is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterIdentity {
    /// The user's sign-in name, else the display name, else the full name.
    pub account: Option<String>,
    pub kind: Option<String>,
    pub tenant: Option<String>,
    pub object_id: Option<String>,
}

impl ClusterIdentity {
    /// `None` when `text` is not the documented object.
    pub fn from_json(text: &str) -> Option<Self> {
        let details: serde_json::Value = serde_json::from_str(text).ok()?;
        let details = details.as_object()?;
        let part = |name: &str| {
            details
                .get(name)?
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        Some(Self {
            account: part("UserPrincipalName")
                .or_else(|| part("DisplayName"))
                .or_else(|| part("FQN")),
            kind: part("Type"),
            tenant: part("Authority"),
            object_id: part("ObjectId"),
        })
    }
}

/// Scopes requested next to the cluster audience so the exchange also
/// returns a refresh token and the id token claims.
const SCOPE_SUFFIX: &str = "offline_access openid profile";

/// Why a cluster URI was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KustoEndpointError {
    Empty,
    /// Not a URL, or a URL with no host.
    Malformed(String),
    /// A scheme other than `https` (or `http` for the local emulator).
    Scheme(String),
    /// A host that is not a Kusto service endpoint: no credential may be
    /// sent there.
    UntrustedHost(String),
}

impl fmt::Display for KustoEndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KustoEndpointError::Empty => write!(f, "the cluster URI is empty"),
            KustoEndpointError::Malformed(detail) => {
                write!(f, "the cluster URI is not a valid address: {detail}")
            }
            KustoEndpointError::Scheme(scheme) => write!(
                f,
                "the cluster URI must use https (got '{scheme}'); plain http is only allowed for a local emulator"
            ),
            KustoEndpointError::UntrustedHost(host) => write!(
                f,
                "'{host}' is not an Azure Data Explorer or Fabric KQL endpoint (expected a host ending in .kusto.windows.net, .kusto.fabric.microsoft.com or another Kusto cloud domain); SQLLY will not send your sign-in there"
            ),
        }
    }
}

impl std::error::Error for KustoEndpointError {}

/// A validated cluster address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KustoEndpoint {
    /// `https://host[:port]`, no trailing slash.
    pub base_url: String,
    /// Lower-cased host name.
    pub host: String,
    /// The Kusto emulator: on this machine (`localhost`, `127.0.0.1`,
    /// `::1`), or over plain http on a private network. Reached without
    /// sign-in, never sent a token.
    pub local: bool,
    /// The database named in the URI path (`https://c.kusto.windows.net/Samples`),
    /// the same shorthand Kusto connection strings use.
    pub database_from_path: Option<String>,
    /// Set for an Azure Monitor address. `base_url` then keeps the resource
    /// path, which is part of the cluster and never a database.
    pub monitor: Option<MonitorAddress>,
}

impl KustoEndpoint {
    /// Parse and validate a cluster URI. A bare host gets `https://`; a
    /// `Data Source=…` connection-string fragment is accepted too.
    pub fn parse(input: &str) -> Result<KustoEndpoint, KustoEndpointError> {
        let source = connection_string_source(input.trim());
        let text = source.as_deref().unwrap_or(input);
        let text = text.trim().trim_end_matches('/');
        if text.is_empty() {
            return Err(KustoEndpointError::Empty);
        }
        let with_scheme = if text.contains("://") {
            text.to_string()
        } else {
            format!("https://{text}")
        };
        let url = url::Url::parse(&with_scheme)
            .map_err(|e| KustoEndpointError::Malformed(e.to_string()))?;
        let host = url
            .host_str()
            .map(|h| {
                h.trim_matches(|c| c == '[' || c == ']')
                    .to_ascii_lowercase()
            })
            .filter(|h| !h.is_empty())
            .ok_or_else(|| KustoEndpointError::Malformed("no host".to_string()))?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(KustoEndpointError::Malformed(
                "credentials in the URI are not supported".to_string(),
            ));
        }
        // Plain http outside loopback is how an emulator in a container or on
        // a lab machine is reached. `local` is what keeps tokens away from it.
        let local = is_loopback(&host) || url.scheme() == "http" && is_private_host(&host);
        match url.scheme() {
            "https" => {}
            "http" if local => {}
            other => return Err(KustoEndpointError::Scheme(other.to_string())),
        }
        if !local && !is_kusto_host(&host) {
            return Err(KustoEndpointError::UntrustedHost(host));
        }
        if let Some(address) = MonitorAddress::from_url(&url) {
            let address = address.map_err(|e| KustoEndpointError::Malformed(e.to_string()))?;
            return Ok(KustoEndpoint {
                base_url: address.canonical(),
                host,
                local: false,
                database_from_path: None,
                monitor: Some(address),
            });
        }
        let authority = match url.port() {
            Some(port) if host.contains(':') => format!("[{host}]:{port}"),
            Some(port) => format!("{host}:{port}"),
            None if host.contains(':') => format!("[{host}]"),
            None => host.clone(),
        };
        let database_from_path = url
            .path_segments()
            .and_then(|mut segments| segments.find(|s| !s.is_empty()))
            .map(|s| {
                percent_encoding::percent_decode_str(s)
                    .decode_utf8_lossy()
                    .into_owned()
            });
        Ok(KustoEndpoint {
            base_url: format!("{}://{authority}", url.scheme()),
            host,
            local,
            database_from_path,
            monitor: None,
        })
    }

    /// The Entra scope a token for this cluster is minted with: the
    /// cluster's own audience plus the refresh/id-token scopes. `None` for a
    /// local emulator, which takes no token.
    pub fn token_scope(&self) -> Option<String> {
        if let Some(address) = &self.monitor {
            return Some(format!("{}/.default {SCOPE_SUFFIX}", address.host.audience));
        }
        (!self.local).then(|| format!("https://{}/.default {SCOPE_SUFFIX}", self.host))
    }

    /// The audience a token for this cluster carries, without a trailing
    /// slash: what the Azure CLI and managed identity call the resource.
    /// `None` for a local emulator.
    pub fn token_resource(&self) -> Option<String> {
        if let Some(address) = &self.monitor {
            return Some(address.host.audience.to_string());
        }
        self.accepts_token()
            .then(|| format!("https://{}", self.host))
    }

    /// The cloud this cluster lives in; `None` for a local emulator.
    pub fn cloud(&self) -> Option<KustoCloud> {
        self.accepts_token()
            .then(|| KustoCloud::of_host(&self.host))
    }

    pub fn kind(&self) -> KustoClusterKind {
        if let Some(address) = &self.monitor {
            match address.host.api {
                MonitorApi::ResourceGraph => KustoClusterKind::ResourceGraph,
                _ => KustoClusterKind::AzureMonitor,
            }
        } else if self.local {
            KustoClusterKind::Emulator
        } else if self.host.contains(".kusto.fabric.") {
            KustoClusterKind::FabricEventhouse
        } else if self.host.contains(".kusto.azuresynapse.") {
            KustoClusterKind::SynapsePool
        } else {
            KustoClusterKind::Cluster
        }
    }

    /// Whether a bearer token may be sent to this endpoint.
    pub fn accepts_token(&self) -> bool {
        !self.local && is_kusto_host(&self.host)
    }
}

/// Whether `text` can be an Entra tenant: its ID or a domain name.
pub fn is_tenant(text: &str) -> bool {
    let text = text.trim();
    text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !text.contains("..")
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
}

/// Whether `text` can be an Entra application ID, which is a GUID.
pub fn is_client_id(text: &str) -> bool {
    uuid::Uuid::parse_str(text.trim()).is_ok()
}

/// The cloud a token scope belongs to when it is a Kusto cluster outside the
/// public cloud, where SQLLY's own browser sign-in is not registered.
pub fn national_cloud_of_scope(scope: &str) -> Option<KustoCloud> {
    let resource = scope.split_whitespace().next()?;
    // Only the name counts: an Azure Monitor audience names no resource, so
    // it is not an address `KustoEndpoint::parse` takes.
    let url = url::Url::parse(resource.strip_suffix("/.default")?).ok()?;
    url.host_str()
        .filter(|host| is_kusto_host(host))
        .map(KustoCloud::of_host)
        .filter(|cloud| *cloud != KustoCloud::Public)
}

/// Whether `host` is a Kusto service endpoint (case-insensitive).
pub fn is_kusto_host(host: &str) -> bool {
    if monitor_host(host).is_some() {
        return true;
    }
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    KUSTO_HOST_SUFFIXES
        .iter()
        .any(|suffix| host.ends_with(suffix) && host.len() > suffix.len())
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// A private-network address, or a one-word machine or container name.
/// Anything with a dot that is not such an address is a public name.
fn is_private_host(host: &str) -> bool {
    use std::net::IpAddr;
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_private(),
        Ok(IpAddr::V6(ip)) => (ip.segments()[0] & 0xfe00) == 0xfc00,
        Err(_) => !host.contains('.') && !host.contains(':'),
    }
}

/// Connection-string keys naming the cluster.
pub const KUSTO_DATA_SOURCE_KEYS: &[&str] = &[
    "data source",
    "datasource",
    "addr",
    "address",
    "server",
    "network address",
    "cluster",
];

/// Connection-string keys naming the database.
pub const KUSTO_DATABASE_KEYS: &[&str] = &["initial catalog", "database", "db"];

/// The cluster and database a Kusto connection string names. Every reader
/// of one (a pasted cluster URI, the connection-URL parser, the
/// Kusto.Explorer import) goes through this, so they agree on the keys and
/// on quoting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KustoConnectionString {
    /// Trimmed, lower-cased keys with unquoted values, in order.
    pub pairs: Vec<(String, String)>,
}

impl KustoConnectionString {
    /// `None` when `text` is not `key=value[;…]` (a bare cluster URI, whose
    /// query string may hold an `=`, is not a connection string).
    pub fn parse(text: &str) -> Option<KustoConnectionString> {
        if !text.contains('=') || text.contains("://") && !text.contains(';') {
            return None;
        }
        Some(KustoConnectionString {
            pairs: crate::connection_url::connection_string_pairs(text),
        })
    }

    /// The first non-blank value under any of `keys`.
    pub fn value(&self, keys: &[&str]) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(key, value)| keys.contains(&key.as_str()) && !value.trim().is_empty())
            .map(|(_, value)| value.trim())
    }

    /// The cluster (`Data Source` and its aliases).
    pub fn data_source(&self) -> Option<&str> {
        self.value(KUSTO_DATA_SOURCE_KEYS)
    }

    /// The database (`Initial Catalog` and its aliases).
    pub fn database(&self) -> Option<&str> {
        self.value(KUSTO_DATABASE_KEYS)
    }
}

/// The `Data Source` value of a Kusto connection string, if `text` is one.
fn connection_string_source(text: &str) -> Option<String> {
    KustoConnectionString::parse(text)?
        .data_source()
        .map(str::to_string)
}

/// The Entra scope a Kusto profile signs in with, or `None` when its
/// cluster URI is not a Kusto endpoint (nothing may be minted for it).
pub fn kusto_token_scope(server: &str) -> Option<String> {
    KustoEndpoint::parse(server).ok()?.token_scope()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_accepted_host_has_the_cloud_its_name_says() {
        use crate::kusto_monitor::MONITOR_HOSTS;
        let expected = |host: &str| match host.rsplit('.').next().unwrap() {
            "us" => KustoCloud::UsGovernment,
            "cn" => KustoCloud::China,
            "gov" => KustoCloud::UsNat,
            "scloud" => KustoCloud::UsSec,
            "fr" => KustoCloud::France,
            "de" => KustoCloud::Germany,
            "sg" => KustoCloud::Singapore,
            _ if host.ends_with(".usgovcloudapi.net") => KustoCloud::UsGovernment,
            _ => KustoCloud::Public,
        };
        let clusters = KUSTO_HOST_SUFFIXES.iter().map(|s| format!("c{s}"));
        let monitors = MONITOR_HOSTS.iter().map(|entry| entry.host.to_string());
        for host in clusters.chain(monitors) {
            assert_eq!(KustoCloud::of_host(&host), expected(&host), "{host}");
        }
    }

    #[test]
    fn an_azure_monitor_scope_names_its_cloud() {
        for entry in crate::kusto_monitor::MONITOR_HOSTS {
            let cloud = KustoCloud::of_host(entry.host);
            assert_eq!(
                national_cloud_of_scope(&format!("{}/.default openid", entry.audience)),
                (cloud != KustoCloud::Public).then_some(cloud),
                "{}",
                entry.host
            );
        }
    }

    #[test]
    fn an_azure_monitor_token_is_for_the_audience_in_every_sign_in() {
        let endpoint = KustoEndpoint::parse(
            "https://adx.monitor.azure.us/subscriptions/11111111-1111-1111-1111-111111111111/resourcegroups/g/providers/microsoft.operationalinsights/workspaces/w",
        )
        .unwrap();
        assert_eq!(
            endpoint.token_resource().as_deref(),
            Some("https://kusto.kusto.usgovcloudapi.net")
        );
        assert_eq!(endpoint.cloud(), Some(KustoCloud::UsGovernment));
    }

    // Regression: three parsers read Kusto connection strings with
    // different key sets and quoting, so a string Kusto.Explorer imported
    // was refused when pasted. One parser now serves all of them.
    #[test]
    fn connection_strings_are_read_one_way() {
        let endpoint = KustoEndpoint::parse(
            r#"Data Source="https://help.kusto.windows.net";Initial Catalog=X"#,
        )
        .unwrap();
        assert_eq!(endpoint.base_url, "https://help.kusto.windows.net");
        let endpoint = KustoEndpoint::parse("Cluster=help.kusto.windows.net;db=Samples").unwrap();
        assert_eq!(endpoint.host, "help.kusto.windows.net");
        let parsed =
            KustoConnectionString::parse("Cluster='help.kusto.windows.net';DB=Samples;Fed=true")
                .unwrap();
        assert_eq!(parsed.data_source(), Some("help.kusto.windows.net"));
        assert_eq!(parsed.database(), Some("Samples"));
        // A bare URI with a query string is not a connection string.
        assert!(KustoConnectionString::parse("https://help.kusto.windows.net/?a=b").is_none());
    }

    #[test]
    fn accepts_kusto_clouds() {
        for (input, base) in [
            (
                "https://help.kusto.windows.net",
                "https://help.kusto.windows.net",
            ),
            ("help.kusto.windows.net/", "https://help.kusto.windows.net"),
            (
                "https://MyCluster.WestEurope.kusto.windows.net:443",
                "https://mycluster.westeurope.kusto.windows.net",
            ),
            (
                "https://trd-abc.z1.kusto.fabric.microsoft.com",
                "https://trd-abc.z1.kusto.fabric.microsoft.com",
            ),
            (
                "https://c.kusto.chinacloudapi.cn",
                "https://c.kusto.chinacloudapi.cn",
            ),
            (
                "https://c.kusto.usgovcloudapi.net",
                "https://c.kusto.usgovcloudapi.net",
            ),
            (
                "https://c.kusto.data.microsoft.com",
                "https://c.kusto.data.microsoft.com",
            ),
        ] {
            let endpoint = KustoEndpoint::parse(input).unwrap();
            assert_eq!(endpoint.base_url, base, "{input}");
            assert!(endpoint.accepts_token());
        }
    }

    #[test]
    fn path_names_the_database() {
        let endpoint = KustoEndpoint::parse("https://help.kusto.windows.net/Samples").unwrap();
        assert_eq!(endpoint.database_from_path.as_deref(), Some("Samples"));
        let endpoint =
            KustoEndpoint::parse("Data Source=https://help.kusto.windows.net;Initial Catalog=x")
                .unwrap();
        assert_eq!(endpoint.base_url, "https://help.kusto.windows.net");
    }

    #[test]
    fn refuses_hosts_that_are_not_kusto() {
        for input in [
            "https://evil.example.com",
            "https://kusto.windows.net.evil.com",
            "https://evilkusto.windows.net",
            "https://.kusto.windows.net",
            "https://help.kusto.windows.net@evil.com",
            "http://help.kusto.windows.net",
            "ftp://help.kusto.windows.net",
            "https://10.0.0.5",
        ] {
            assert!(KustoEndpoint::parse(input).is_err(), "{input}");
        }
        assert_eq!(KustoEndpoint::parse("  "), Err(KustoEndpointError::Empty));
    }

    #[test]
    fn local_emulator_is_reached_without_a_token() {
        let endpoint = KustoEndpoint::parse("http://localhost:8080").unwrap();
        assert!(endpoint.local);
        assert_eq!(endpoint.base_url, "http://localhost:8080");
        assert!(!endpoint.accepts_token());
        assert_eq!(endpoint.token_scope(), None);
        assert!(KustoEndpoint::parse("http://127.0.0.1:8080").unwrap().local);
    }

    #[test]
    fn an_emulator_on_a_private_network_never_gets_a_token() {
        for input in [
            "http://192.168.1.20:8080",
            "http://10.0.0.5:8080",
            "http://kusto-emulator:8080",
            "http://[fd00::5]:8080",
        ] {
            let endpoint = KustoEndpoint::parse(input).expect(input);
            assert_eq!(endpoint.kind(), KustoClusterKind::Emulator, "{input}");
            assert!(!endpoint.accepts_token(), "{input}");
            assert_eq!(endpoint.token_scope(), None);
            assert_eq!(endpoint.token_resource(), None);
            assert_eq!(endpoint.cloud(), None);
        }
        // Public addresses and names still need https and a Kusto host.
        for input in [
            "http://203.0.113.8",
            "http://evil.example.com",
            "http://help.kusto.windows.net",
            "https://192.168.1.20",
            "https://kusto-emulator",
        ] {
            assert!(KustoEndpoint::parse(input).is_err(), "{input}");
        }
    }

    // A token request sent to the wrong cloud's login service would hand one
    // cloud's credentials to another, so each pair is spelled out.
    #[test]
    fn each_cloud_signs_in_at_its_own_authority() {
        for (host, authority) in [
            ("c.kusto.windows.net", "https://login.microsoftonline.com"),
            (
                "c.kusto.fabric.microsoft.com",
                "https://login.microsoftonline.com",
            ),
            (
                "c.kusto.azuresynapse.net",
                "https://login.microsoftonline.com",
            ),
            (
                "c.kusto.usgovcloudapi.net",
                "https://login.microsoftonline.us",
            ),
            (
                "c.kusto.fabric.microsoft.us",
                "https://login.microsoftonline.us",
            ),
            (
                "c.kusto.chinacloudapi.cn",
                "https://login.partner.microsoftonline.cn",
            ),
            (
                "c.kusto.azuresynapse.azure.cn",
                "https://login.partner.microsoftonline.cn",
            ),
            (
                "c.kusto.core.eaglex.ic.gov",
                "https://login.microsoftonline.eaglex.ic.gov",
            ),
            (
                "c.kusto.core.microsoft.scloud",
                "https://login.microsoftonline.microsoft.scloud",
            ),
            (
                "c.kusto.sovcloud-api.fr",
                "https://login.sovcloud-identity.fr",
            ),
            (
                "c.kusto.sovcloud-api.de",
                "https://login.sovcloud-identity.de",
            ),
            (
                "c.kusto.sovcloud-api.sg",
                "https://login.sovcloud-identity.sg",
            ),
        ] {
            let endpoint = KustoEndpoint::parse(host).expect(host);
            let cloud = endpoint.cloud().expect(host);
            assert_eq!(cloud.login_authority(), authority, "{host}");
            assert_eq!(endpoint.token_resource(), Some(format!("https://{host}")));
        }
    }

    #[test]
    fn the_cluster_names_the_account() {
        let user = ClusterIdentity::from_json(
            r#"{"UserPrincipalName":"ann@contoso.example","DisplayName":"Ann","Type":"aaduser","Authority":"t-1","ObjectId":"o-1"}"#,
        )
        .unwrap();
        assert_eq!(user.account.as_deref(), Some("ann@contoso.example"));
        assert_eq!(user.tenant.as_deref(), Some("t-1"));
        let app = ClusterIdentity::from_json(
            r#"{"UserPrincipalName":"","DisplayName":null,"FQN":"aadapp=1;t-1"}"#,
        )
        .unwrap();
        assert_eq!(app.account.as_deref(), Some("aadapp=1;t-1"));
        assert_eq!(app.kind, None);
        assert_eq!(ClusterIdentity::from_json("ann"), None);
    }

    // These become part of a web address and a command line.
    #[test]
    fn hostile_tenants_and_client_ids_are_refused() {
        const APP: &str = "11111111-2222-3333-4444-555555555555";
        for tenant in [
            "", "a/b", "../x", "a b", "-x", "x&y", "a?b", "a..b", "\"a\"",
        ] {
            assert!(!is_tenant(tenant), "{tenant:?}");
        }
        assert!(is_tenant("contoso.onmicrosoft.com"));
        assert!(is_tenant(APP));
        assert!(is_client_id(APP));
        assert!(!is_client_id("app; rm"));
    }

    #[test]
    fn a_scope_tells_when_browser_sign_in_cannot_work() {
        let scope = |server: &str| kusto_token_scope(server).unwrap();
        assert_eq!(
            national_cloud_of_scope(&scope("https://c.kusto.usgovcloudapi.net")),
            Some(KustoCloud::UsGovernment)
        );
        assert_eq!(
            national_cloud_of_scope(&scope("https://help.kusto.windows.net")),
            None
        );
        assert_eq!(
            national_cloud_of_scope("https://database.windows.net/.default offline_access"),
            None
        );
    }

    #[test]
    fn the_address_tells_the_kind_of_cluster() {
        for (input, kind) in [
            ("https://help.kusto.windows.net", KustoClusterKind::Cluster),
            (
                "https://trd-abc.z1.kusto.fabric.microsoft.com",
                KustoClusterKind::FabricEventhouse,
            ),
            (
                "https://pool.ws.kusto.azuresynapse.net",
                KustoClusterKind::SynapsePool,
            ),
            ("http://localhost:8080", KustoClusterKind::Emulator),
            (
                "https://api.loganalytics.azure.com/v1/workspaces/11111111-2222-3333-4444-555555555555",
                KustoClusterKind::AzureMonitor,
            ),
            (
                "https://ade.loganalytics.io/subscriptions/11111111-2222-3333-4444-555555555555",
                KustoClusterKind::AzureMonitor,
            ),
            (
                "https://management.azure.com",
                KustoClusterKind::ResourceGraph,
            ),
        ] {
            assert_eq!(KustoEndpoint::parse(input).unwrap().kind(), kind, "{input}");
        }
    }

    #[test]
    fn scope_is_the_cluster_audience() {
        assert_eq!(
            kusto_token_scope("https://help.kusto.windows.net/Samples").as_deref(),
            Some("https://help.kusto.windows.net/.default offline_access openid profile")
        );
        assert_eq!(kusto_token_scope("https://evil.example.com"), None);
    }
}
