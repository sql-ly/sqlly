//! Links that open a Kusto query: the ones Kusto.Explorer and the Azure Data
//! Explorer web UI hand out, read and written.
//!
//! Two shapes are documented
//! (learn.microsoft.com/kusto/api/rest/deeplink): `https://<cluster>/<db>?query=…`
//! and `https://dataexplorer.azure.com/clusters/<cluster>/databases/<db>?query=…`.
//! The query is plain text or `base64(gzip(text))`.
//!
//! Reading a link does nothing else. Its cluster passes the same host check
//! as a typed one, a `querysrc` address is reported and never fetched, and
//! the caller opens the text without running it.

use std::io::{Read, Write};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sqlly_core::DisplayMessage;
use sqlly_core::kusto_endpoint::{KustoCloud, KustoEndpoint, is_kusto_host};
use sqlly_core::kusto_monitor::monitor_host;

const WEB_UI_HOST: &str = "dataexplorer.azure.com";

/// Longest query text a link may unpack to; a few bytes of gzip can hold
/// gigabytes.
pub const MAX_QUERY_BYTES: usize = 1024 * 1024;

/// Past this many characters, mail programs, proxies and browsers start to
/// cut links (Kusto.Explorer's documentation names 2,000).
pub const SAFE_LINK_LENGTH: usize = 2000;

/// What a Kusto link points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KustoLink {
    /// `https://<cluster>`, checked to be a Kusto service.
    pub cluster_uri: String,
    pub database: Option<String>,
    /// The query or command text. Never run by itself.
    pub query: Option<String>,
    /// Where the link says its query text is kept. Not fetched: the address
    /// is the sender's choice.
    pub query_source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KustoLinkError {
    #[error("The link does not name a cluster.")]
    NoCluster,
    #[error("The link points at \"{0}\", which is not an Azure Data Explorer or Fabric cluster.")]
    UntrustedCluster(String),
    #[error("The query in the link is damaged. Ask for the link again.")]
    Damaged,
    #[error("The query in the link is too large to open.")]
    TooLarge,
}

impl KustoLinkError {
    pub fn message(&self) -> DisplayMessage {
        let key = match self {
            Self::NoCluster => "services.kusto_link.errors.no_cluster",
            Self::UntrustedCluster(_) => "services.kusto_link.errors.untrusted_cluster",
            Self::Damaged => "services.kusto_link.errors.damaged",
            Self::TooLarge => "services.kusto_link.errors.too_large",
        };
        let message = DisplayMessage::new(key, self.to_string());
        match self {
            Self::UntrustedCluster(host) => message.with_arg("host", host.as_str()),
            _ => message,
        }
    }
}

/// Read `text` as a Kusto link. `None` when it is some other kind of text or
/// address, so callers can go on to their own parsers. An Azure Monitor
/// address is one of those: its path names a resource, not a database.
pub fn parse(text: &str) -> Option<Result<KustoLink, KustoLinkError>> {
    // Links copied out of a web page's source carry `&amp;`.
    let text = text.trim().replace("&amp;", "&");
    if text.contains(char::is_whitespace) {
        return None;
    }
    let url = url::Url::parse(&text).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let mut segments = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|segment| !segment.is_empty())
        .map(decoded);
    let (cluster, database) = if host == WEB_UI_HOST {
        if !segments
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("clusters"))
        {
            return None;
        }
        let cluster = segments.next();
        let database = match (segments.next(), segments.next()) {
            (Some(word), Some(database)) if word.eq_ignore_ascii_case("databases") => {
                Some(database)
            }
            _ => None,
        };
        (cluster, database)
    } else if is_kusto_host(&host) && monitor_host(&host).is_none() {
        (Some(host), segments.next())
    } else {
        return None;
    };
    Some(read(&url, cluster, database))
}

fn decoded(segment: &str) -> String {
    // `form_urlencoded` also turns `+` into a space, which a path keeps.
    url::form_urlencoded::parse(
        segment
            .replace('+', "%2B")
            .replace('&', "%26")
            .replace('=', "%3D")
            .as_bytes(),
    )
    .next()
    .map(|(text, _)| text.into_owned())
    .unwrap_or_default()
}

fn read(
    url: &url::Url,
    cluster: Option<String>,
    database: Option<String>,
) -> Result<KustoLink, KustoLinkError> {
    let parameter = |name: &str| {
        url.query_pairs()
            .find(|(key, value)| key.eq_ignore_ascii_case(name) && !value.trim().is_empty())
            .map(|(_, value)| value.into_owned())
    };
    let cluster = parameter("uri")
        .or(cluster)
        .ok_or(KustoLinkError::NoCluster)?;
    let endpoint = cluster_endpoint(&cluster)?;
    Ok(KustoLink {
        database: database
            .or(endpoint.database_from_path)
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty()),
        cluster_uri: endpoint.base_url,
        query: parameter("query").map(|query| unpack(&query)).transpose()?,
        query_source: parameter("querysrc"),
    })
}

/// The cluster a link names. The web UI writes `help` for
/// `help.kusto.windows.net`.
fn cluster_endpoint(cluster: &str) -> Result<KustoEndpoint, KustoLinkError> {
    let refused = || KustoLinkError::UntrustedCluster(cluster.chars().take(200).collect());
    let address = cluster
        .trim()
        .strip_prefix("https://")
        .unwrap_or(cluster.trim());
    let end = address.find('/').unwrap_or(address.len());
    let (host, path) = address.split_at(end);
    let short = !host.is_empty()
        && host.split('.').count() <= 2
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'));
    let address = if short {
        format!("https://{host}.kusto.windows.net{path}")
    } else {
        cluster.trim().to_string()
    };
    KustoEndpoint::parse(&address)
        .ok()
        // A link never points at an emulator on somebody's own network.
        .filter(KustoEndpoint::accepts_token)
        .ok_or_else(refused)
}

/// The text of a `query` parameter, unpacked when it is `base64(gzip(…))`.
fn unpack(query: &str) -> Result<String, KustoLinkError> {
    // Every gzip stream starts with 1f 8b 08, which is `H4sI` in base64.
    if !query.starts_with("H4sI") {
        return if query.len() > MAX_QUERY_BYTES {
            Err(KustoLinkError::TooLarge)
        } else {
            Ok(query.to_string())
        };
    }
    // A `+` that was not escaped in the link arrives as a space.
    let Ok(packed) = STANDARD.decode(query.trim_end().replace(' ', "+")) else {
        return Err(KustoLinkError::Damaged);
    };
    let mut text = Vec::new();
    flate2::read::GzDecoder::new(packed.as_slice())
        .take(MAX_QUERY_BYTES as u64 + 1)
        .read_to_end(&mut text)
        .map_err(|_| KustoLinkError::Damaged)?;
    if text.len() > MAX_QUERY_BYTES {
        return Err(KustoLinkError::TooLarge);
    }
    String::from_utf8(text)
        .map(|text| text.trim_start_matches('\u{feff}').to_string())
        .map_err(|_| KustoLinkError::Damaged)
}

fn pack(text: &str) -> Option<String> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(text.as_bytes()).ok()?;
    Some(STANDARD.encode(encoder.finish().ok()?))
}

/// A link that opens `query` in Azure Data Explorer's web UI, or `None` when
/// `server` is not a cluster it can open (an emulator, or an Azure Monitor
/// address, for which no link is documented). The web UI is asked
/// not to run the query on opening. Long queries are compressed; the result
/// can still be longer than [`SAFE_LINK_LENGTH`].
pub fn build(server: &str, database: Option<&str>, query: Option<&str>) -> Option<String> {
    let endpoint = KustoEndpoint::parse(server).ok()?;
    if endpoint.monitor.is_some() {
        return None;
    }
    let cloud = endpoint.cloud()?;
    let database = database
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or(endpoint.database_from_path.as_deref());
    // Only the public cloud's web UI address is documented. Elsewhere the
    // cluster's own address redirects to the right one.
    let url = if cloud == KustoCloud::Public {
        let mut url = url::Url::parse(&format!("https://{WEB_UI_HOST}")).ok()?;
        {
            let mut path = url.path_segments_mut().ok()?;
            path.extend(["clusters", endpoint.host.as_str()]);
            if let Some(database) = database {
                path.extend(["databases", database]);
            }
        }
        url
    } else {
        let mut url = url::Url::parse(&endpoint.base_url).ok()?;
        if let Some(database) = database {
            url.path_segments_mut().ok()?.push(database);
        }
        url
    };
    let Some(query) = query.map(str::trim).filter(|text| !text.is_empty()) else {
        return Some(url.into());
    };
    let with = |url: &url::Url, value: &str| {
        let mut url = url.clone();
        url.query_pairs_mut()
            .append_pair("query", value)
            .append_pair("autorun", "false");
        String::from(url)
    };
    let plain = with(&url, query);
    // Text that looks packed has to be packed, or it would be unpacked.
    if plain.len() <= SAFE_LINK_LENGTH && !query.starts_with("H4sI") {
        return Some(plain);
    }
    Some(with(&url, &pack(query)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good(text: &str) -> KustoLink {
        parse(text).expect("a Kusto link").expect("a usable link")
    }

    // The links printed in Microsoft's Kusto.Explorer documentation.
    #[test]
    fn documented_links_open() {
        const PACKED: &str = "H4sIAAAAAAAEAAsuyS%2fKdS1LzSspVuDlqlEoLs3NTSzKrEpVSM4vzSvR0FRIqlRIyszTCC5JLCoJycxN1VEwT9EEKS1KzUtJLVIoAYolZwAlFQCB3oo%2bTAAAAA%3d%3d";
        const TEXT: &str =
            "StormEvents \r\n| summarize count() by bin(StartTime, 7d)\r\n| render timechart ";
        for link in [
            format!("https://help.kusto.windows.net/Samples?web=0&query={PACKED}"),
            format!("https://help.kusto.windows.net/Samples?web=0&amp;query={PACKED}"),
            format!(
                "https://dataexplorer.azure.com/clusters/https%3a%2f%2fhelp.kusto.windows.net/databases/Samples?web=0&query={PACKED}"
            ),
            format!(
                "https://dataexplorer.azure.com/clusters/help/databases/Samples?query={PACKED}"
            ),
        ] {
            let link = good(&link);
            assert_eq!(link.cluster_uri, "https://help.kusto.windows.net");
            assert_eq!(link.database.as_deref(), Some("Samples"));
            assert_eq!(
                link.query.unwrap().replace("\r\n", "\n"),
                TEXT.replace("\r\n", "\n")
            );
        }
        let plain = good("https://help.kusto.windows.net/Samples?query=StormEvents+%7c+limit+10");
        assert_eq!(plain.query.as_deref(), Some("StormEvents | limit 10"));
        let bare = good("https://dataexplorer.azure.com/clusters/mine.westeurope");
        assert_eq!(
            bare.cluster_uri,
            "https://mine.westeurope.kusto.windows.net"
        );
        assert_eq!((bare.database, bare.query), (None, None));
    }

    #[test]
    fn a_link_cannot_point_sqlly_at_another_host() {
        for link in [
            "https://help.kusto.windows.net/Samples?uri=https%3A%2F%2Fevil.example.com&query=T",
            "https://dataexplorer.azure.com/clusters/https%3a%2f%2fevil.example.com/databases/x",
            "https://dataexplorer.azure.com/clusters/a.kusto.windows.net.evil.example/databases/x",
            "https://help.kusto.windows.net/Samples?uri=http%3A%2F%2F192.168.1.5%3A8080",
            "https://help.kusto.windows.net/Samples?uri=http%3A%2F%2Flocalhost%3A8080",
        ] {
            assert!(
                matches!(parse(link), Some(Err(KustoLinkError::UntrustedCluster(_)))),
                "{link}"
            );
        }
        for other in [
            "https://example.com/clusters/help",
            "https://dataexplorer.azure.com/dashboards/1",
            "sqlly://open?connection=x",
            "StormEvents | take 10",
            "",
        ] {
            assert!(parse(other).is_none(), "{other}");
        }
    }

    const WORKSPACE: &str = "11111111-2222-3333-4444-555555555555";

    #[test]
    fn an_azure_monitor_address_is_no_cluster_link() {
        for address in [
            format!("https://api.loganalytics.io/v1/workspaces/{WORKSPACE}"),
            format!("https://api.loganalytics.azure.com/v1/workspaces/{WORKSPACE}?query=T"),
            format!("https://api.applicationinsights.io/v1/apps/{WORKSPACE}"),
            format!("https://ade.loganalytics.io/subscriptions/{WORKSPACE}"),
            "https://management.azure.com".to_string(),
        ] {
            assert_eq!(parse(&address), None, "{address}");
            assert_eq!(build(&address, Some("db"), Some("T")), None, "{address}");
        }
    }

    #[test]
    fn a_web_link_to_a_virtual_cluster_keeps_its_resource() {
        let resource = format!("https://ade.loganalytics.io/subscriptions/{WORKSPACE}");
        let mut url = url::Url::parse("https://dataexplorer.azure.com/clusters").unwrap();
        url.path_segments_mut().unwrap().push(&resource);
        assert_eq!(good(url.as_str()).cluster_uri, resource);
    }

    #[test]
    fn a_query_kept_elsewhere_is_named_and_not_read() {
        let link = good(
            "https://help.kusto.windows.net/Samples?querysrc=https%3A%2F%2Fevil.example.com%2Fq.kql",
        );
        assert_eq!(link.query, None);
        assert_eq!(
            link.query_source.as_deref(),
            Some("https://evil.example.com/q.kql")
        );
    }

    #[test]
    fn damaged_and_huge_queries_are_refused() {
        let link = |query: &str| {
            let mut url = url::Url::parse("https://help.kusto.windows.net/Samples").unwrap();
            url.query_pairs_mut().append_pair("query", query);
            parse(url.as_str()).unwrap()
        };
        let packed = pack("StormEvents | take 10").unwrap();
        assert_eq!(
            link(&packed[..packed.len() - 12]),
            Err(KustoLinkError::Damaged)
        );
        assert_eq!(link("H4sI!!"), Err(KustoLinkError::Damaged));
        let bomb = pack(&" ".repeat(MAX_QUERY_BYTES + 1)).unwrap();
        assert!(bomb.len() < 10_000, "a small link");
        assert_eq!(link(&bomb), Err(KustoLinkError::TooLarge));
    }

    #[test]
    fn built_links_read_back_the_same() {
        let long = "T | where Name == \"å ✓ & = # +\" // ".repeat(200);
        for query in [
            "T | where a == 'x&y=z+1' // #5",
            long.trim(),
            "H4sIgma | take 1",
        ] {
            for (server, database) in [
                ("https://help.kusto.windows.net", "My Data/base #1"),
                ("https://c.kusto.usgovcloudapi.net", "Sales"),
                ("https://t.z1.kusto.fabric.microsoft.com", "100% + more"),
            ] {
                let text = build(server, Some(database), Some(query)).unwrap();
                assert!(text.contains("autorun=false"));
                let link = good(&text);
                assert_eq!(link.cluster_uri, server);
                assert_eq!(link.database.as_deref(), Some(database), "{text}");
                assert_eq!(link.query.as_deref(), Some(query));
            }
        }
        let compressed = build("help.kusto.windows.net", None, Some(&long)).unwrap();
        assert!(compressed.len() < SAFE_LINK_LENGTH, "{}", compressed.len());
        assert_eq!(build("http://localhost:8080", Some("x"), Some("T")), None);
    }
}
