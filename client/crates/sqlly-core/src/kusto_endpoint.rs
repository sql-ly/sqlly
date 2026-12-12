//! Azure Data Explorer / Fabric KQL cluster addresses.
//!
//! A Kusto connection is a cluster URI (`https://help.kusto.windows.net`)
//! plus a database. Microsoft Entra tokens are minted for the cluster's own
//! audience and sent as a bearer header, so the address decides where a
//! credential goes: [`KustoEndpoint::parse`] accepts only genuine Kusto
//! service hosts over HTTPS (public, Fabric, China and US Government
//! clouds), plus a loopback emulator that is never sent a token. Every
//! consumer (the driver, the token minting, the connection editor's inline
//! validation) reads the address through this one parser.

use std::fmt;

/// Host-name suffixes of Microsoft's Kusto service endpoints.
pub const KUSTO_HOST_SUFFIXES: &[&str] = &[
    ".kusto.windows.net",
    ".kustomfa.windows.net",
    ".kusto.fabric.microsoft.com",
    ".kusto.data.microsoft.com",
    ".kusto.chinacloudapi.cn",
    ".kusto.usgovcloudapi.net",
];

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
    /// A loopback emulator (`localhost`, `127.0.0.1`, `::1`): reached
    /// without sign-in, never sent a token.
    pub local: bool,
    /// The database named in the URI path (`https://c.kusto.windows.net/Samples`),
    /// the same shorthand Kusto connection strings use.
    pub database_from_path: Option<String>,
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
        let local = is_loopback(&host);
        match url.scheme() {
            "https" => {}
            "http" if local => {}
            other => return Err(KustoEndpointError::Scheme(other.to_string())),
        }
        if !local && !is_kusto_host(&host) {
            return Err(KustoEndpointError::UntrustedHost(host));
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
        })
    }

    /// The Entra scope a token for this cluster is minted with: the
    /// cluster's own audience plus the refresh/id-token scopes. `None` for a
    /// local emulator, which takes no token.
    pub fn token_scope(&self) -> Option<String> {
        (!self.local).then(|| format!("https://{}/.default {SCOPE_SUFFIX}", self.host))
    }

    /// Whether a bearer token may be sent to this endpoint.
    pub fn accepts_token(&self) -> bool {
        !self.local && is_kusto_host(&self.host)
    }
}

/// Whether `host` is a Kusto service endpoint (case-insensitive).
pub fn is_kusto_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    KUSTO_HOST_SUFFIXES
        .iter()
        .any(|suffix| host.ends_with(suffix) && host.len() > suffix.len())
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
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
    fn scope_is_the_cluster_audience() {
        assert_eq!(
            kusto_token_scope("https://help.kusto.windows.net/Samples").as_deref(),
            Some("https://help.kusto.windows.net/.default offline_access openid profile")
        );
        assert_eq!(kusto_token_scope("https://evil.example.com"), None);
    }
}
