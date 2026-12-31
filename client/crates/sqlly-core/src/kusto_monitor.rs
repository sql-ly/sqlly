//! Azure Monitor addresses a Kusto connection may point at: Log Analytics
//! workspaces, Application Insights resources and Azure Resource Graph.
//!
//! Three services speak KQL behind different doors:
//!
//! - The *virtual clusters* (`ade.loganalytics.io`, `adx.monitor.azure.com`,
//!   …) speak the Kusto protocol. The subscription, resource group or
//!   resource is in the URL path, which is part of the cluster address and
//!   not a database name, and the token is for the Kusto service itself
//!   rather than for the host.
//! - The *query APIs* (`api.loganalytics.azure.com`,
//!   `api.applicationinsights.io`) are plain REST with their own audiences.
//! - Resource Graph is an Azure Resource Manager call.
//!
//! [`MONITOR_HOSTS`] is the whole list of hosts that may receive a token. A
//! host is matched exactly, or at a dot boundary where Microsoft documents
//! regional names below it.

use std::fmt;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use sqlly_lang::kql::dialect::KqlDialect;

use MonitorApi::{AppInsightsQuery, LogsQuery, ResourceGraph, VirtualCluster};

/// How a host is talked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MonitorApi {
    /// The Kusto protocol, below the resource path.
    VirtualCluster,
    /// `POST /v1/workspaces/{id}/query` and `/v1{resource id}/query`.
    LogsQuery,
    /// `POST /v1/apps/{id}/query`.
    AppInsightsQuery,
    /// `POST /providers/Microsoft.ResourceGraph/resources`.
    ResourceGraph,
}

/// One host, and the audience its tokens are minted for.
#[derive(Debug, PartialEq, Eq)]
pub struct MonitorHost {
    pub host: &'static str,
    pub audience: &'static str,
    pub api: MonitorApi,
    /// Regional names below the host are documented too.
    regional: bool,
}

const fn host(
    host: &'static str,
    audience: &'static str,
    api: MonitorApi,
    regional: bool,
) -> MonitorHost {
    MonitorHost {
        host,
        audience,
        api,
        regional,
    }
}

// The virtual clusters below are the ones in the Kusto SDK's
// `wellKnownKustoEndpoints.json` (Azure/azure-kusto-python): exact names, and
// names below them where it lists the dotted suffix. Its internal hosts
// (`adx.int.*`, `adx.aimon.*`) are left out.
//
// Their audiences are what the host answers at `/v1/rest/auth/metadata`
// (`KustoServiceResourceId`). That was read for the public, US government,
// China and France clouds, and is `https://kusto` before the cloud's Kusto
// suffix in each. The other four could not be reached and follow that rule.
const PUBLIC_KUSTO: &str = "https://kusto.kusto.windows.net";
const GOVERNMENT_KUSTO: &str = "https://kusto.kusto.usgovcloudapi.net";
const CHINA_KUSTO: &str = "https://kusto.kusto.chinacloudapi.cn";
const FRANCE_KUSTO: &str = "https://kusto.kusto.sovcloud-api.fr";
const GERMANY_KUSTO: &str = "https://kusto.kusto.sovcloud-api.de";
const SINGAPORE_KUSTO: &str = "https://kusto.kusto.sovcloud-api.sg";
const US_NAT_KUSTO: &str = "https://kusto.kusto.core.eaglex.ic.gov";
const US_SEC_KUSTO: &str = "https://kusto.kusto.core.microsoft.scloud";
// Both Log Analytics hosts take a token for the older name:
// learn.microsoft.com/azure/azure-monitor/fundamentals/azure-monitor-rest-api-index
const LOGS: &str = "https://api.loganalytics.io";

pub static MONITOR_HOSTS: &[MonitorHost] = &[
    host("ade.loganalytics.io", PUBLIC_KUSTO, VirtualCluster, false),
    host(
        "ade.applicationinsights.io",
        PUBLIC_KUSTO,
        VirtualCluster,
        false,
    ),
    host("adx.monitor.azure.com", PUBLIC_KUSTO, VirtualCluster, true),
    host(
        "adx.loganalytics.azure.com",
        PUBLIC_KUSTO,
        VirtualCluster,
        true,
    ),
    host(
        "adx.applicationinsights.azure.com",
        PUBLIC_KUSTO,
        VirtualCluster,
        true,
    ),
    host(
        "adx.monitor.azure.us",
        GOVERNMENT_KUSTO,
        VirtualCluster,
        true,
    ),
    host(
        "adx.loganalytics.azure.us",
        GOVERNMENT_KUSTO,
        VirtualCluster,
        true,
    ),
    host(
        "adx.applicationinsights.azure.us",
        GOVERNMENT_KUSTO,
        VirtualCluster,
        true,
    ),
    host("adx.monitor.azure.cn", CHINA_KUSTO, VirtualCluster, true),
    host(
        "adx.loganalytics.azure.cn",
        CHINA_KUSTO,
        VirtualCluster,
        true,
    ),
    host(
        "adx.applicationinsights.azure.cn",
        CHINA_KUSTO,
        VirtualCluster,
        true,
    ),
    host(
        "adx.monitor.azure.eaglex.ic.gov",
        US_NAT_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.loganalytics.azure.eaglex.ic.gov",
        US_NAT_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.applicationinsights.azure.eaglex.ic.gov",
        US_NAT_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.monitor.azure.microsoft.scloud",
        US_SEC_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.loganalytics.azure.microsoft.scloud",
        US_SEC_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.applicationinsights.azure.microsoft.scloud",
        US_SEC_KUSTO,
        VirtualCluster,
        false,
    ),
    host("adx.monitor.azure.fr", FRANCE_KUSTO, VirtualCluster, false),
    host(
        "adx.loganalytics.azure.fr",
        FRANCE_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.applicationinsights.azure.fr",
        FRANCE_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.monitor.sovcloud-api.fr",
        FRANCE_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.loganalytics.sovcloud-api.fr",
        FRANCE_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.applicationinsights.sovcloud-api.fr",
        FRANCE_KUSTO,
        VirtualCluster,
        false,
    ),
    host("adx.monitor.azure.de", GERMANY_KUSTO, VirtualCluster, false),
    host(
        "adx.loganalytics.azure.de",
        GERMANY_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.applicationinsights.azure.de",
        GERMANY_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.monitor.sovcloud-api.de",
        GERMANY_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.loganalytics.sovcloud-api.de",
        GERMANY_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.applicationinsights.sovcloud-api.de",
        GERMANY_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.monitor.azure.sg",
        SINGAPORE_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.loganalytics.azure.sg",
        SINGAPORE_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.applicationinsights.azure.sg",
        SINGAPORE_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.monitor.sovcloud-api.sg",
        SINGAPORE_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.loganalytics.sovcloud-api.sg",
        SINGAPORE_KUSTO,
        VirtualCluster,
        false,
    ),
    host(
        "adx.applicationinsights.sovcloud-api.sg",
        SINGAPORE_KUSTO,
        VirtualCluster,
        false,
    ),
    host("api.loganalytics.azure.com", LOGS, LogsQuery, false),
    host("api.loganalytics.io", LOGS, LogsQuery, true),
    host(
        "api.loganalytics.us",
        "https://api.loganalytics.us",
        LogsQuery,
        false,
    ),
    host(
        "api.applicationinsights.io",
        "https://api.applicationinsights.io",
        AppInsightsQuery,
        false,
    ),
    host(
        "management.azure.com",
        "https://management.azure.com",
        ResourceGraph,
        false,
    ),
];

/// The entry `name` belongs to, matched without case.
pub fn monitor_host(name: &str) -> Option<&'static MonitorHost> {
    let name = name.trim().trim_end_matches('.').to_ascii_lowercase();
    MONITOR_HOSTS.iter().find(|entry| {
        name.strip_suffix(entry.host).is_some_and(|rest| {
            rest.is_empty()
                || entry.regional
                    && rest
                        .strip_suffix('.')
                        .is_some_and(|label| !label.is_empty() && !label.starts_with('.'))
        })
    })
}

/// Why an address on a Monitor host was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorAddressError {
    /// The path is not one the host serves.
    Path(MonitorApi),
    /// A part of the path cannot be a name or an id.
    Name(String),
    /// `?dialect=` names no dialect.
    Dialect(String),
}

impl fmt::Display for MonitorAddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(MonitorApi::VirtualCluster) => write!(
                f,
                "expected /subscriptions/<id>, optionally followed by /resourcegroups/<name> and /providers/<type>/<name>"
            ),
            Self::Path(MonitorApi::LogsQuery) => write!(
                f,
                "expected /v1/workspaces/<workspace ID> or /v1/subscriptions/<id>/…"
            ),
            Self::Path(MonitorApi::AppInsightsQuery) => {
                write!(f, "expected /v1/apps/<application ID>")
            }
            Self::Path(MonitorApi::ResourceGraph) => {
                write!(f, "expected nothing or /subscriptions/<id>")
            }
            Self::Name(name) => write!(f, "'{name}' is not a valid name or ID"),
            Self::Dialect(name) => write!(f, "'{name}' is not a KQL dialect SQLLY knows"),
        }
    }
}

impl std::error::Error for MonitorAddressError {}

/// An Azure resource id, from a subscription down to one resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmScope {
    pub subscription: String,
    pub resource_group: Option<String>,
    /// `microsoft.operationalinsights/workspaces` and the resource's name;
    /// a child resource keeps its whole type and name path.
    pub resource: Option<(String, String)>,
    segments: Vec<String>,
}

impl ArmScope {
    /// Read an id such as `/subscriptions/…/resourceGroups/…`.
    pub fn parse(id: &str) -> Result<Self, MonitorAddressError> {
        let segments: Vec<String> = id
            .trim()
            .trim_matches('/')
            .split('/')
            .map(str::to_string)
            .collect();
        Self::from_segments(segments, MonitorApi::VirtualCluster)
    }

    fn from_segments(segments: Vec<String>, api: MonitorApi) -> Result<Self, MonitorAddressError> {
        if let Some(bad) = segments.iter().find(|s| !is_name(s)) {
            return Err(MonitorAddressError::Name(bad.clone()));
        }
        let is = |i: usize, word: &str| {
            segments
                .get(i)
                .is_some_and(|s| s.eq_ignore_ascii_case(word))
        };
        let shape = is(0, "subscriptions")
            && match segments.len() {
                2 => true,
                4 => is(2, "resourcegroups"),
                n => n >= 8 && n.is_multiple_of(2) && is(2, "resourcegroups") && is(4, "providers"),
            };
        if !shape {
            return Err(MonitorAddressError::Path(api));
        }
        if !is_guid(&segments[1]) {
            return Err(MonitorAddressError::Name(segments[1].clone()));
        }
        let resource = (segments.len() >= 8).then(|| {
            let tail = &segments[6..];
            let kinds: Vec<&str> = tail.iter().step_by(2).map(String::as_str).collect();
            let names: Vec<&str> = tail.iter().skip(1).step_by(2).map(String::as_str).collect();
            (
                format!("{}/{}", segments[5], kinds.join("/")),
                names.join("/"),
            )
        });
        Ok(Self {
            subscription: segments[1].clone(),
            resource_group: segments.get(3).cloned(),
            resource,
            segments,
        })
    }

    /// The id as a URL path, starting with `/`.
    pub fn path(&self) -> String {
        self.segments
            .iter()
            .map(|s| format!("/{}", utf8_percent_encode(s, PATH_SEGMENT)))
            .collect()
    }

    fn is_app(&self) -> bool {
        self.resource
            .as_ref()
            .is_some_and(|(kind, _)| kind.eq_ignore_ascii_case("microsoft.insights/components"))
    }
}

/// What a URL path segment may hold unescaped.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'(')
    .remove(b')');

/// A path part that stays one path part wherever it is put.
fn is_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 260
        && !matches!(text, "." | "..")
        && !text
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%' | '\'' | '"'))
}

/// The hyphenated form only: `Uuid` also reads braces and `urn:` prefixes.
fn is_guid(text: &str) -> bool {
    text.len() == 36 && uuid::Uuid::parse_str(text).is_ok()
}

/// A workspace or application id: a GUID, or a documented sample name such
/// as `DEMO_WORKSPACE`.
fn is_id(text: &str) -> bool {
    is_guid(text) || matches!(text, "DEMO_WORKSPACE" | "DEMO_APP")
}

/// What the address points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorScope {
    /// Only the host. On a query API the connection's Database names the
    /// workspace or app; on Resource Graph it means every subscription.
    Host,
    Arm(ArmScope),
    /// A workspace id on the logs query API.
    Workspace(String),
    /// An application id on the Application Insights API.
    App(String),
}

/// A validated Azure Monitor address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorAddress {
    pub host: &'static MonitorHost,
    /// `https://host[:port]`.
    pub origin: String,
    pub scope: MonitorScope,
    /// The user's choice, from `?dialect=`.
    pub chosen_dialect: Option<KqlDialect>,
}

impl MonitorAddress {
    /// `None` when the URL's host is not a Monitor one. The caller has
    /// checked the scheme and that the URL carries no credentials.
    pub fn from_url(url: &url::Url) -> Option<Result<Self, MonitorAddressError>> {
        let host = monitor_host(url.host_str()?)?;
        Some(Self::read(host, url))
    }

    fn read(host: &'static MonitorHost, url: &url::Url) -> Result<Self, MonitorAddressError> {
        let mut segments: Vec<String> = url
            .path_segments()
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .map(|s| {
                percent_encoding::percent_decode_str(s)
                    .decode_utf8_lossy()
                    .into_owned()
            })
            .collect();
        if matches!(
            host.api,
            MonitorApi::LogsQuery | MonitorApi::AppInsightsQuery
        ) {
            if segments
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("v1"))
            {
                segments.remove(0);
            }
            // A pasted request URL ends in its verb.
            if segments.len() % 2 == 1
                && segments
                    .last()
                    .is_some_and(|s| matches!(s.as_str(), "query" | "search" | "metadata"))
            {
                segments.pop();
            }
        }
        let named = |word: &str| segments.len() == 2 && segments[0].eq_ignore_ascii_case(word);
        let scope = if segments.is_empty() {
            if host.api == MonitorApi::VirtualCluster {
                return Err(MonitorAddressError::Path(host.api));
            }
            MonitorScope::Host
        } else if host.api == MonitorApi::LogsQuery && named("workspaces") {
            MonitorScope::Workspace(checked_id(&segments[1])?)
        } else if host.api == MonitorApi::AppInsightsQuery {
            if !named("apps") {
                return Err(MonitorAddressError::Path(host.api));
            }
            MonitorScope::App(checked_id(&segments[1])?)
        } else {
            let scope = ArmScope::from_segments(segments, host.api)?;
            if host.api == MonitorApi::ResourceGraph && scope.resource_group.is_some() {
                return Err(MonitorAddressError::Path(host.api));
            }
            MonitorScope::Arm(scope)
        };
        let chosen_dialect = url
            .query_pairs()
            .find(|(key, _)| key.eq_ignore_ascii_case("dialect"))
            .map(|(_, value)| {
                dialect_from_id(&value)
                    .ok_or_else(|| MonitorAddressError::Dialect(value.into_owned()))
            })
            .transpose()?;
        let name = url.host_str().unwrap_or(host.host).to_ascii_lowercase();
        Ok(Self {
            host,
            origin: match url.port() {
                Some(port) => format!("https://{name}:{port}"),
                None => format!("https://{name}"),
            },
            scope,
            chosen_dialect,
        })
    }

    /// The address without the dialect choice: what requests are sent below.
    pub fn request_base(&self) -> String {
        let path = match &self.scope {
            MonitorScope::Host => String::new(),
            MonitorScope::Arm(scope) if self.host.api == MonitorApi::LogsQuery => {
                format!("/v1{}", scope.path())
            }
            MonitorScope::Arm(scope) => scope.path(),
            MonitorScope::Workspace(id) => format!("/v1/workspaces/{id}"),
            MonitorScope::App(id) => format!("/v1/apps/{id}"),
        };
        format!("{}{path}", self.origin)
    }

    /// The address as it is stored on a connection.
    pub fn canonical(&self) -> String {
        match self.chosen_dialect {
            Some(dialect) => format!("{}?dialect={}", self.request_base(), dialect_id(dialect)),
            None => self.request_base(),
        }
    }

    /// The dialect the user chose, else the one the address serves.
    pub fn dialect(&self) -> KqlDialect {
        if let Some(chosen) = self.chosen_dialect {
            return chosen;
        }
        match self.host.api {
            MonitorApi::ResourceGraph => KqlDialect::ResourceGraph,
            MonitorApi::AppInsightsQuery => KqlDialect::ApplicationInsights,
            MonitorApi::LogsQuery => KqlDialect::LogAnalytics,
            MonitorApi::VirtualCluster => {
                let app = matches!(&self.scope, MonitorScope::Arm(scope) if scope.is_app())
                    || self.host.host.contains("applicationinsights");
                if app {
                    KqlDialect::ApplicationInsights
                } else {
                    KqlDialect::LogAnalytics
                }
            }
        }
    }

    /// The one resource the address names. On a virtual cluster it is also
    /// the name of its only database.
    pub fn resource_name(&self) -> Option<&str> {
        match &self.scope {
            MonitorScope::Arm(scope) => scope.resource.as_ref().map(|(_, name)| name.as_str()),
            _ => None,
        }
    }
}

fn checked_id(text: &str) -> Result<String, MonitorAddressError> {
    if is_id(text) {
        Ok(text.to_string())
    } else {
        Err(MonitorAddressError::Name(text.to_string()))
    }
}

/// The scope a connection's Database field names on a query API whose
/// address is only the host: a workspace or app id, or a resource id.
pub fn scope_from_database(
    api: MonitorApi,
    database: &str,
) -> Result<MonitorScope, MonitorAddressError> {
    let database = database.trim();
    match api {
        MonitorApi::LogsQuery if database.starts_with('/') => {
            ArmScope::parse(database).map(MonitorScope::Arm)
        }
        MonitorApi::LogsQuery => checked_id(database).map(MonitorScope::Workspace),
        MonitorApi::AppInsightsQuery => checked_id(database).map(MonitorScope::App),
        MonitorApi::VirtualCluster | MonitorApi::ResourceGraph => {
            Err(MonitorAddressError::Path(api))
        }
    }
}

/// Stable ids, stored in connection addresses.
pub fn dialect_id(dialect: KqlDialect) -> &'static str {
    match dialect {
        KqlDialect::DataExplorer => "data_explorer",
        KqlDialect::FabricEventhouse => "fabric_eventhouse",
        KqlDialect::LogAnalytics => "log_analytics",
        KqlDialect::ApplicationInsights => "application_insights",
        KqlDialect::Sentinel => "sentinel",
        KqlDialect::DefenderXdr => "defender_xdr",
        KqlDialect::ResourceGraph => "resource_graph",
    }
}

pub fn dialect_from_id(id: &str) -> Option<KqlDialect> {
    KqlDialect::ALL
        .into_iter()
        .find(|dialect| dialect_id(*dialect).eq_ignore_ascii_case(id.trim()))
}

/// The dialect a Kusto connection's server address stands for. This is the
/// one place that decides it; what a dialect allows is
/// [`sqlly_lang::kql::dialect`]'s business.
pub fn dialect_for_server(server: &str) -> KqlDialect {
    match crate::kusto_endpoint::KustoEndpoint::parse(server) {
        Ok(endpoint) => match &endpoint.monitor {
            Some(address) => address.dialect(),
            None => KqlDialect::from_host(&endpoint.host),
        },
        Err(_) => KqlDialect::default(),
    }
}

/// What a query asks of the logs query API beyond its text. It is written
/// as comment lines above the query, so it is saved and shared with it:
///
/// ```text
/// // sqlly timespan: P1D
/// // sqlly endpoint: search
/// AppRequests | count
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MonitorOptions {
    /// An ISO 8601 duration, or `start/end`.
    pub timespan: Option<String>,
    /// Use the search endpoint, which Basic and Auxiliary tables need.
    pub search: bool,
}

/// An option line SQLLY could not read. It is an error rather than ignored:
/// a query run without the time span it states reads far more data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorOptionError {
    Timespan(String),
    Endpoint(String),
}

impl fmt::Display for MonitorOptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timespan(text) => write!(
                f,
                "'{text}' is not a time span. Use an ISO 8601 duration such as PT12H or P7D, or two UTC times separated by a slash."
            ),
            Self::Endpoint(text) => write!(f, "'{text}' is not an endpoint. Use query or search."),
        }
    }
}

impl std::error::Error for MonitorOptionError {}

impl MonitorOptions {
    /// Read the comment lines above the first line of the query. Later ones
    /// are part of the query (or of a string in it) and mean nothing here.
    pub fn read(text: &str) -> Result<Self, MonitorOptionError> {
        let mut options = Self::default();
        for line in text.lines().map(str::trim) {
            if line.is_empty() {
                continue;
            }
            let Some(comment) = line.strip_prefix("//").or_else(|| line.strip_prefix("--")) else {
                break;
            };
            let comment = comment.trim_start();
            let Some(rest) = comment
                .get(..5)
                .filter(|word| word.eq_ignore_ascii_case("sqlly"))
                .map(|_| &comment[5..])
            else {
                continue;
            };
            let Some((name, value)) = rest.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "timespan" => {
                    if !is_timespan(value) {
                        return Err(MonitorOptionError::Timespan(value.to_string()));
                    }
                    options.timespan = Some(value.to_string());
                }
                "endpoint" => {
                    options.search = match value.to_ascii_lowercase().as_str() {
                        "search" => true,
                        "query" => false,
                        _ => return Err(MonitorOptionError::Endpoint(value.to_string())),
                    }
                }
                _ => {}
            }
        }
        Ok(options)
    }

    /// The lines [`Self::read`] reads back, each ending in a line break.
    pub fn lines(&self) -> String {
        let mut out = String::new();
        if let Some(timespan) = &self.timespan {
            out.push_str(&format!("// sqlly timespan: {timespan}\n"));
        }
        if self.search {
            out.push_str("// sqlly endpoint: search\n");
        }
        out
    }
}

/// Whether the service's `timespan` parameter takes `text`: an ISO 8601
/// duration, or a start and end separated by `/`.
pub fn is_timespan(text: &str) -> bool {
    match text.split_once('/') {
        None => is_duration(text),
        Some((start, end)) => match (instant(start), instant(end)) {
            (Some(start), Some(end)) => start < end,
            _ => false,
        },
    }
}

/// The length of a time span [`is_timespan`] accepts, in seconds.
pub fn timespan_seconds(text: &str) -> Option<u64> {
    if !is_timespan(text) {
        return None;
    }
    if let Some((start, end)) = text.split_once('/') {
        return u64::try_from((instant(end)? - instant(start)?).num_seconds()).ok();
    }
    let mut seconds = 0_u64;
    let mut number = 0_u64;
    let mut in_time = false;
    for c in text.chars() {
        let unit = match (c, in_time) {
            ('P', _) => continue,
            ('T', _) => {
                in_time = true;
                continue;
            }
            ('W', _) => 604_800,
            ('D', _) => 86_400,
            ('H', _) => 3_600,
            ('M', true) => 60,
            ('S', _) => 1,
            _ => {
                number = number * 10 + u64::from(c.to_digit(10)?);
                continue;
            }
        };
        // At most six digits a part, so none of this overflows.
        seconds += number * unit;
        number = 0;
    }
    Some(seconds)
}

fn instant(text: &str) -> Option<chrono::NaiveDateTime> {
    let text = text.trim();
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|t| t.naive_utc())
        .ok()
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
        })
}

/// `P[nW][nD][T[nH][nM][nS]]`, whole numbers, at least one part. Months and
/// years have no fixed length and are not accepted.
fn is_duration(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('P') else {
        return false;
    };
    let (date, time) = match rest.split_once('T') {
        Some((date, time)) => (date, Some(time)),
        None => (rest, None),
    };
    let parts = |mut text: &str, units: &str| -> Option<usize> {
        let mut units = units.chars();
        let mut count = 0;
        while !text.is_empty() {
            let digits = text.bytes().take_while(u8::is_ascii_digit).count();
            let unit = text[digits..].chars().next()?;
            if digits == 0 || digits > 6 || !units.any(|u| u == unit) {
                return None;
            }
            text = &text[digits + unit.len_utf8()..];
            count += 1;
        }
        Some(count)
    };
    match (parts(date, "WD"), time.map(|time| parts(time, "HMS"))) {
        (Some(date), None) => date > 0,
        (Some(_), Some(Some(time))) => time > 0,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kusto_endpoint::{KustoEndpoint, is_kusto_host, kusto_token_scope};

    const SUB: &str = "11111111-2222-3333-4444-555555555555";

    fn address(text: &str) -> MonitorAddress {
        KustoEndpoint::parse(text)
            .unwrap_or_else(|e| panic!("{text}: {e}"))
            .monitor
            .unwrap_or_else(|| panic!("{text} is not a Monitor address"))
    }

    #[test]
    fn a_lookalike_host_never_gets_a_token() {
        for host in [
            "evilade.loganalytics.io",
            "x.ade.loganalytics.io",
            "ade.loganalytics.io.evil.com",
            "ade-loganalytics.io",
            "loganalytics.io",
            "evil-api.loganalytics.azure.com",
            "x.api.loganalytics.azure.com",
            ".adx.monitor.azure.com",
            "eviladx.monitor.azure.us",
            "adx.int.monitor.azure.com",
            "adx.aimon.applicationinsights.azure.com",
            "x.adx.monitor.azure.fr",
            "x.management.azure.com",
            "management.azure.com.evil.com",
            "evilmanagement.azure.com",
        ] {
            assert!(monitor_host(host).is_none(), "{host}");
            assert!(!is_kusto_host(host), "{host}");
            let url = format!("https://{host}/subscriptions/{SUB}");
            assert_eq!(kusto_token_scope(&url), None, "{host}");
        }
        assert!(monitor_host("eastus.adx.monitor.azure.com").is_some());
        assert!(monitor_host("usgovvirginia.adx.monitor.azure.us").is_some());
        assert!(monitor_host("ADE.LogAnalytics.IO").is_some());
    }

    /// Regression guard for the main promise: these hosts refuse a token
    /// minted for their own name.
    #[test]
    fn the_token_is_for_the_audience_not_the_host() {
        for (url, audience) in [
            (
                format!("https://ade.loganalytics.io/subscriptions/{SUB}"),
                "https://kusto.kusto.windows.net",
            ),
            (
                format!("https://adx.monitor.azure.us/subscriptions/{SUB}"),
                "https://kusto.kusto.usgovcloudapi.net",
            ),
            (
                format!("https://api.loganalytics.azure.com/v1/workspaces/{SUB}"),
                "https://api.loganalytics.io",
            ),
            (
                format!("https://api.applicationinsights.io/v1/apps/{SUB}/query"),
                "https://api.applicationinsights.io",
            ),
            (
                "https://management.azure.com".to_string(),
                "https://management.azure.com",
            ),
        ] {
            assert_eq!(
                kusto_token_scope(&url).as_deref(),
                Some(format!("{audience}/.default offline_access openid profile").as_str()),
                "{url}"
            );
        }
    }

    #[test]
    fn the_resource_path_is_part_of_the_cluster_and_not_a_database() {
        let text = format!(
            "https://ade.loganalytics.io/subscriptions/{SUB}/resourcegroups/my%20rg/providers/microsoft.operationalinsights/workspaces/contoso/"
        );
        let endpoint = KustoEndpoint::parse(&text).unwrap();
        assert_eq!(endpoint.base_url, text.trim_end_matches('/'));
        assert_eq!(endpoint.database_from_path, None);
        let address = endpoint.monitor.unwrap();
        assert_eq!(address.resource_name(), Some("contoso"));
        assert_eq!(address.dialect(), KqlDialect::LogAnalytics);
        let MonitorScope::Arm(scope) = &address.scope else {
            panic!("expected a resource");
        };
        assert_eq!(scope.resource_group.as_deref(), Some("my rg"));
    }

    #[test]
    fn stored_addresses_read_back_the_same() {
        for text in [
            format!("https://ade.applicationinsights.io/subscriptions/{SUB}"),
            format!("https://api.loganalytics.azure.com/v1/workspaces/{SUB}?dialect=sentinel"),
            format!("https://api.loganalytics.io/v1/subscriptions/{SUB}/resourceGroups/rg"),
            "https://management.azure.com".to_string(),
        ] {
            let first = address(&text);
            assert_eq!(first.canonical(), text);
            assert_eq!(address(&first.canonical()), first);
            assert!(!first.request_base().contains('?'));
        }
    }

    #[test]
    fn paths_the_host_does_not_serve_are_refused() {
        for text in [
            "https://ade.loganalytics.io".to_string(),
            "https://ade.loganalytics.io/Samples".to_string(),
            "https://ade.loganalytics.io/subscriptions/not-a-guid".to_string(),
            format!("https://api.loganalytics.azure.com/v1/apps/{SUB}"),
            "https://api.loganalytics.azure.com/v1/workspaces/a%2Fb".to_string(),
            format!("https://api.applicationinsights.io/v1/subscriptions/{SUB}"),
            format!("https://management.azure.com/subscriptions/{SUB}/resourceGroups/rg"),
            format!("https://ade.loganalytics.io/subscriptions/{SUB}?dialect=sql"),
            format!("http://ade.loganalytics.io/subscriptions/{SUB}"),
        ] {
            assert!(KustoEndpoint::parse(&text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_dialect_follows_the_address_until_the_user_chooses() {
        let app = format!(
            "https://adx.monitor.azure.com/subscriptions/{SUB}/resourcegroups/rg/providers/Microsoft.Insights/components/web"
        );
        assert_eq!(dialect_for_server(&app), KqlDialect::ApplicationInsights);
        assert_eq!(
            dialect_for_server(&format!("{app}?dialect=defender_xdr")),
            KqlDialect::DefenderXdr
        );
        assert_eq!(
            dialect_for_server("https://management.azure.com"),
            KqlDialect::ResourceGraph
        );
        assert_eq!(
            dialect_for_server("https://help.kusto.windows.net"),
            KqlDialect::DataExplorer
        );
        for dialect in KqlDialect::ALL {
            assert_eq!(dialect_from_id(dialect_id(dialect)), Some(dialect));
        }
    }

    #[test]
    fn a_database_can_name_the_workspace_on_a_bare_host() {
        assert_eq!(
            scope_from_database(MonitorApi::LogsQuery, SUB),
            Ok(MonitorScope::Workspace(SUB.to_string()))
        );
        for hostile in ["", "../x", "a/b", "x?y=1", "/subscriptions/../x"] {
            assert!(
                scope_from_database(MonitorApi::LogsQuery, hostile).is_err(),
                "{hostile}"
            );
        }
    }

    #[test]
    fn options_come_only_from_the_lines_above_the_query() {
        let options = MonitorOptions {
            timespan: Some("PT12H".into()),
            search: true,
        };
        let text = format!("// a note\n{}T | count", options.lines());
        assert_eq!(MonitorOptions::read(&text), Ok(options));
        assert_eq!(
            MonitorOptions::read("T\n// sqlly timespan: P1D\n| count"),
            Ok(MonitorOptions::default())
        );
        assert!(MonitorOptions::read("-- sqlly timespan: yesterday\nT").is_err());
        assert!(MonitorOptions::read("// sqlly endpoint: fast\nT").is_err());
    }

    #[test]
    fn a_time_span_has_the_length_it_states() {
        for (text, seconds) in [
            ("P1D", 86_400),
            ("P1DT6H30M", 109_800),
            ("P2W", 1_209_600),
            ("PT90S", 90),
            ("2026-01-01/2026-01-04", 259_200),
            ("2026-01-01T00:00:00Z/2026-01-01T06:00:00Z", 21_600),
        ] {
            assert_eq!(timespan_seconds(text), Some(seconds), "{text}");
        }
        assert_eq!(timespan_seconds("P1M"), None);
        assert_eq!(timespan_seconds("2026-01-02/2026-01-01"), None);
    }

    #[test]
    fn time_spans() {
        for good in [
            "P1D",
            "PT12H",
            "P1DT6H30M",
            "P2W",
            "2026-01-01/2026-01-02",
            "2026-01-01T00:00:00Z/2026-01-01T06:00:00Z",
        ] {
            assert!(is_timespan(good), "{good}");
        }
        for bad in [
            "",
            "P",
            "PT",
            "P1DT",
            "1D",
            "P1M",
            "P1Y",
            "PT5D",
            "PT1M1H",
            "P-1D",
            "PéD",
            "2026-01-02/2026-01-01",
            "2026-01-01/",
            "P1D\", \"x\": \"",
        ] {
            assert!(!is_timespan(bad), "{bad}");
        }
    }
}
