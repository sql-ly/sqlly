//! Discovery of SQL Server instances enabled by Azure Arc.
//!
//! Arc-registered SQL Servers are ARM resources of type
//! `Microsoft.AzureArcData/sqlServerInstances`. They run on customer machines
//! (`Microsoft.HybridCompute/machines`), so they have no public FQDN and no
//! Azure firewall: the host name comes from the machine's reported DNS name and
//! the connection is a plain SQL Server one with Entra authentication.
//!
//! Listing is best effort. A subscription where the account lacks read access
//! (or where the Arc resource provider is not registered) is skipped and
//! counted, never turned into an error, so Azure SQL discovery is unaffected.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use sqlly_core::{ArcHostInfo, AzureDiscoveryKind, AzureSqlDiscovery};

use crate::security::azure::{AzureSubscription, EntraAccountProfile, resource_group_from_id};
use crate::security::azure_discovery::ARM_BASE;
use crate::security::token_flow::HttpTransport;

/// Stable GA api-version of the `Microsoft.AzureArcData` provider. 2026-01-01
/// is the first stable version that reports `properties.serviceType`
/// (`Engine`, `SSRS`, `SSAS`, `SSIS`, `PBIRS`), which tells a database engine
/// apart from Reporting/Analysis/Integration Services registrations.
pub const ARC_DATA_API_VERSION: &str = "2026-01-01";
/// Stable GA api-version of the `Microsoft.HybridCompute` provider; reports
/// `properties.networkProfile.networkInterfaces[].ipAddresses[]`.
pub const HYBRID_COMPUTE_API_VERSION: &str = "2024-07-10";
/// SQL Server's default instance name.
pub const DEFAULT_INSTANCE_NAME: &str = "MSSQLSERVER";
const DEFAULT_SQL_PORT: u16 = 1433;
/// Guards against a provider that keeps handing back a `nextLink`.
const MAX_PAGES: usize = 100;

/// One `sqlServerInstances` resource, reduced to what discovery needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArcSqlInstance {
    pub id: String,
    pub name: String,
    pub location: String,
    pub resource_group: String,
    pub container_resource_id: String,
    pub instance_name: String,
    pub version: Option<String>,
    pub edition: Option<String>,
    pub status: Option<String>,
    /// First static TCP port reported by the Arc extension, if any.
    pub static_port: Option<u16>,
    /// `properties.serviceType` (`Engine`, `SSRS`, …) when ARM reports it.
    pub service_type: Option<String>,
}

/// Component services that Arc registers as `sqlServerInstances` but that are
/// not database engines (no TDS endpoint), matched by instance name when an
/// older agent leaves `serviceType` out.
const NON_ENGINE_INSTANCE_NAMES: [&str; 4] = ["SSRS", "PBIRS", "SSAS", "SSIS"];

impl ArcSqlInstance {
    /// True when the instance is a database engine a client can connect to.
    /// Uses `serviceType` when present; otherwise drops the well-known
    /// Reporting/Analysis/Integration Services instance names.
    pub fn is_engine(&self) -> bool {
        match self.service_type.as_deref() {
            Some(t) => t.eq_ignore_ascii_case("Engine"),
            None => !NON_ENGINE_INSTANCE_NAMES
                .iter()
                .any(|n| self.instance_name.eq_ignore_ascii_case(n)),
        }
    }
}

/// What discovery needs from a `Microsoft.HybridCompute/machines` GET.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArcMachine {
    /// `dnsFqdn`, then `machineFqdn`.
    pub fqdn: Option<String>,
    /// Computer name (`osProfile.computerName`, else the resource name).
    pub short_name: Option<String>,
    /// Every address on every reported network interface, as ARM sent them.
    pub ip_addresses: Vec<String>,
}

/// One page of a `sqlServerInstances` list response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArcSqlInstancePage {
    pub instances: Vec<ArcSqlInstance>,
    pub next_link: Option<String>,
}

/// Result of an Arc discovery pass for one account.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArcDiscoveryResult {
    pub discoveries: Vec<AzureSqlDiscovery>,
    /// Subscriptions where ARM refused the listing (403 / consent).
    pub denied_subscriptions: usize,
    /// Subscriptions that failed for any other reason (network, 5xx, bad JSON).
    pub failed_subscriptions: usize,
}

#[derive(Debug, Deserialize)]
struct InstanceListResponse {
    #[serde(default)]
    value: Vec<InstanceItem>,
    #[serde(default, rename = "nextLink")]
    next_link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InstanceItem {
    id: String,
    name: String,
    #[serde(default)]
    location: String,
    #[serde(default)]
    properties: InstanceProperties,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstanceProperties {
    container_resource_id: Option<String>,
    instance_name: Option<String>,
    version: Option<String>,
    edition: Option<String>,
    status: Option<String>,
    tcp_static_ports: Option<String>,
    service_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MachineResponse {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    properties: MachineProperties,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MachineProperties {
    dns_fqdn: Option<String>,
    machine_fqdn: Option<String>,
    #[serde(default)]
    os_profile: Option<OsProfile>,
    #[serde(default)]
    network_profile: Option<NetworkProfile>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OsProfile {
    computer_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NetworkProfile {
    #[serde(default)]
    network_interfaces: Vec<NetworkInterface>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NetworkInterface {
    #[serde(default)]
    ip_addresses: Vec<IpAddressEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct IpAddressEntry {
    address: Option<String>,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Last path segment of an ARM id (the resource name).
fn last_segment(id: &str) -> &str {
    id.trim_end_matches('/').rsplit('/').next().unwrap_or(id)
}

/// First parseable port in a comma/space separated port list.
fn first_port(ports: &str) -> Option<u16> {
    ports
        .split([',', ';', ' '])
        .find_map(|p| p.trim().parse::<u16>().ok().filter(|p| *p != 0))
}

/// Parses one page of `GET .../providers/Microsoft.AzureArcData/sqlServerInstances`.
pub fn parse_arc_sql_instances(
    subscription_id: &str,
    body: &str,
) -> Result<ArcSqlInstancePage, String> {
    let parsed: InstanceListResponse = serde_json::from_str(body)
        .map_err(|e| format!("invalid Azure Arc SQL instances JSON: {e}"))?;
    let instances = parsed
        .value
        .into_iter()
        .map(|item| {
            let resource_group = resource_group_from_id(&item.id);
            let props = item.properties;
            let instance_name = non_empty(props.instance_name)
                .unwrap_or_else(|| DEFAULT_INSTANCE_NAME.to_string());
            // Older agents report only the machine name; rebuild the full id.
            let container_resource_id = match non_empty(props.container_resource_id) {
                Some(id) if id.starts_with('/') => id,
                Some(machine) => format!(
                    "/subscriptions/{subscription_id}/resourceGroups/{resource_group}/providers/Microsoft.HybridCompute/machines/{machine}"
                ),
                None => String::new(),
            };
            ArcSqlInstance {
                id: item.id,
                name: item.name,
                location: item.location,
                resource_group,
                container_resource_id,
                instance_name,
                version: non_empty(props.version),
                edition: non_empty(props.edition),
                status: non_empty(props.status),
                static_port: props.tcp_static_ports.as_deref().and_then(first_port),
                service_type: non_empty(props.service_type),
            }
        })
        .collect();
    Ok(ArcSqlInstancePage {
        instances,
        next_link: non_empty(parsed.next_link),
    })
}

/// Host name a client should dial for a `Microsoft.HybridCompute/machines`
/// GET response: `dnsFqdn`, then `machineFqdn`, then the machine name.
pub fn parse_machine_host(body: &str) -> Option<String> {
    let machine = parse_machine(body)?;
    machine.fqdn.or(machine.short_name)
}

/// Parses a `Microsoft.HybridCompute/machines` GET response.
pub fn parse_machine(body: &str) -> Option<ArcMachine> {
    let parsed: MachineResponse = serde_json::from_str(body).ok()?;
    let props = parsed.properties;
    let fqdn = non_empty(props.dns_fqdn).or_else(|| non_empty(props.machine_fqdn));
    let short_name = props
        .os_profile
        .and_then(|o| non_empty(o.computer_name))
        .or_else(|| non_empty(parsed.name));
    let ip_addresses = props
        .network_profile
        .map(|n| {
            n.network_interfaces
                .into_iter()
                .flat_map(|nic| nic.ip_addresses)
                .filter_map(|ip| non_empty(ip.address))
                .collect()
        })
        .unwrap_or_default();
    Some(ArcMachine {
        fqdn,
        short_name,
        ip_addresses,
    })
}

/// Addresses worth trying for a machine, best first: the FQDN, the short host
/// name, private IPv4, other IPv4, then global IPv6. Loopback, unspecified,
/// IPv4 link-local (169.254/16, APIPA) and IPv6 link-local (fe80::/10)
/// addresses are dropped, as is anything that does not parse as an IP.
pub fn host_candidates(machine: &ArcMachine) -> Vec<String> {
    use std::net::IpAddr;
    let mut out: Vec<String> = Vec::new();
    let mut push = |v: String| {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(&v)) {
            out.push(v);
        }
    };
    if let Some(fqdn) = &machine.fqdn {
        push(fqdn.clone());
    }
    if let Some(short) = &machine.short_name {
        push(short.clone());
    }
    let mut ips: Vec<IpAddr> = machine
        .ip_addresses
        .iter()
        .filter_map(|a| a.trim().parse::<IpAddr>().ok())
        .filter(|ip| match ip {
            IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()),
            IpAddr::V6(v6) => {
                !(v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80)
            }
        })
        .collect();
    // Stable sort: private IPv4 first, other IPv4, then IPv6.
    ips.sort_by_key(|ip| match ip {
        IpAddr::V4(v4) if v4.is_private() => 0,
        IpAddr::V4(_) => 1,
        IpAddr::V6(_) => 2,
    });
    for ip in ips {
        push(ip.to_string());
    }
    out
}

/// Builds the SQL Server `server` string: `host` for the default instance,
/// `host\instance` for a named one, plus `,port` only for a non-default static
/// port (a named instance without a static port is resolved by SQL Browser).
pub fn arc_server_string(host: &str, instance_name: &str, static_port: Option<u16>) -> String {
    let mut server = host.trim().to_string();
    let instance = instance_name.trim();
    if !instance.is_empty() && !instance.eq_ignore_ascii_case(DEFAULT_INSTANCE_NAME) {
        server.push('\\');
        server.push_str(instance);
    }
    if let Some(port) = static_port.filter(|p| *p != DEFAULT_SQL_PORT) {
        server.push(',');
        server.push_str(&port.to_string());
    }
    server
}

/// Display name for an instance: `MACHINE` or `MACHINE\INSTANCE`.
pub fn arc_display_name(instance: &ArcSqlInstance) -> String {
    let machine = if instance.container_resource_id.is_empty() {
        instance.name.as_str()
    } else {
        last_segment(&instance.container_resource_id)
    };
    if instance
        .instance_name
        .eq_ignore_ascii_case(DEFAULT_INSTANCE_NAME)
    {
        machine.to_string()
    } else {
        format!("{machine}\\{}", instance.instance_name)
    }
}

/// Turns an Arc instance into a discovery row. Arc instances expose no
/// database list through this path, so the row targets `master`.
pub fn arc_instance_to_discovery(
    account: &EntraAccountProfile,
    subscription: &AzureSubscription,
    instance: &ArcSqlInstance,
    host: &str,
    candidates: Vec<String>,
) -> AzureSqlDiscovery {
    AzureSqlDiscovery {
        account_id: account.id.0.clone(),
        username: account.username.clone(),
        tenant_id: account.tenant_id.clone(),
        subscription_id: subscription.subscription_id.clone(),
        subscription_name: Some(subscription.display_name.clone()),
        resource_group: instance.resource_group.clone(),
        server_id: instance.id.clone(),
        server_name: arc_display_name(instance),
        server_fqdn: arc_server_string(host, &instance.instance_name, instance.static_port),
        location: instance.location.clone(),
        database_id: format!("{}/databases/master", instance.id),
        database_name: "master".to_string(),
        service_tier: instance
            .version
            .clone()
            .or_else(|| instance.edition.clone()),
        status: instance.status.clone(),
        linked_profile_id: None,
        kind: AzureDiscoveryKind::ArcSqlServer,
        arc_host: Some(ArcHostInfo {
            machine_name: arc_display_name(instance)
                .split('\\')
                .next()
                .unwrap_or_default()
                .to_string(),
            instance_name: instance.instance_name.clone(),
            static_port: instance.static_port,
            candidates,
        }),
    }
}

/// Appends Arc rows to the Azure SQL rows, dropping any Arc row whose
/// `database_id` is already present so a re-run never duplicates entries.
pub fn merge_discoveries(
    mut azure_sql: Vec<AzureSqlDiscovery>,
    arc: Vec<AzureSqlDiscovery>,
) -> Vec<AzureSqlDiscovery> {
    let mut seen: BTreeSet<String> = azure_sql.iter().map(|d| d.database_id.clone()).collect();
    for row in arc {
        if seen.insert(row.database_id.clone()) {
            azure_sql.push(row);
        }
    }
    azure_sql
}

enum ListFailure {
    Denied,
    Failed,
}

/// Lists Arc SQL instances over an injected [`HttpTransport`].
pub struct ArcDiscoveryClient<T: HttpTransport> {
    transport: T,
}

impl<T: HttpTransport> ArcDiscoveryClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    /// Every Arc SQL instance in a subscription, following `nextLink`.
    async fn list_instances(
        &self,
        subscription_id: &str,
        access_token: &str,
    ) -> Result<Vec<ArcSqlInstance>, ListFailure> {
        let mut url = Some(format!(
            "{ARM_BASE}/subscriptions/{subscription_id}/providers/Microsoft.AzureArcData/sqlServerInstances?api-version={ARC_DATA_API_VERSION}"
        ));
        let mut out = Vec::new();
        let mut pages = 0;
        while let Some(current) = url.take() {
            pages += 1;
            if pages > MAX_PAGES {
                break;
            }
            let response = self
                .transport
                .get_with_bearer(&current, access_token)
                .await
                .map_err(|_| ListFailure::Failed)?;
            match response.status {
                200..=299 => {}
                401 | 403 => return Err(ListFailure::Denied),
                // Provider not registered on this subscription: nothing to list.
                404 => return Ok(out),
                409 if response.body.contains("MissingSubscriptionRegistration")
                    || response.body.contains("NoRegisteredProviderFound") =>
                {
                    return Ok(out);
                }
                _ => return Err(ListFailure::Failed),
            }
            let page = parse_arc_sql_instances(subscription_id, &response.body)
                .map_err(|_| ListFailure::Failed)?;
            out.extend(page.instances);
            // Only follow links back to ARM so a bad response cannot send the
            // bearer token elsewhere.
            url = page
                .next_link
                .filter(|link| link.starts_with(ARM_BASE) && link != &current);
        }
        Ok(out)
    }

    /// Reads a machine's names and addresses; `None` when the GET fails.
    async fn machine(&self, machine_id: &str, access_token: &str) -> Option<ArcMachine> {
        let url = format!("{ARM_BASE}{machine_id}?api-version={HYBRID_COMPUTE_API_VERSION}");
        let response = self
            .transport
            .get_with_bearer(&url, access_token)
            .await
            .ok()?;
        if !(200..300).contains(&response.status) {
            return None;
        }
        parse_machine(&response.body)
    }

    /// Lists every Arc SQL instance visible to `account` across
    /// `subscriptions` and resolves each distinct machine's host once (machine
    /// lookups run concurrently). Never fails: problems are counted.
    pub async fn discover(
        &self,
        account: &EntraAccountProfile,
        subscriptions: &[AzureSubscription],
        access_token: &str,
    ) -> ArcDiscoveryResult {
        let mut result = ArcDiscoveryResult::default();
        let mut found: Vec<(&AzureSubscription, ArcSqlInstance)> = Vec::new();
        for subscription in subscriptions {
            match self
                .list_instances(&subscription.subscription_id, access_token)
                .await
            {
                Ok(instances) => found.extend(
                    instances
                        .into_iter()
                        .filter(ArcSqlInstance::is_engine)
                        .map(|i| (subscription, i)),
                ),
                Err(ListFailure::Denied) => result.denied_subscriptions += 1,
                Err(ListFailure::Failed) => result.failed_subscriptions += 1,
            }
        }

        let machine_ids: BTreeSet<String> = found
            .iter()
            .map(|(_, i)| i.container_resource_id.clone())
            .filter(|id| !id.is_empty())
            .collect();
        let lookups = machine_ids
            .iter()
            .map(|id| async move { (id.clone(), self.machine(id, access_token).await) });
        let machines: BTreeMap<String, Option<ArcMachine>> = futures::future::join_all(lookups)
            .await
            .into_iter()
            .collect();

        for (subscription, instance) in &found {
            let machine = machines
                .get(&instance.container_resource_id)
                .cloned()
                .flatten();
            let host = machine
                .as_ref()
                .and_then(|m| m.fqdn.clone().or_else(|| m.short_name.clone()))
                .unwrap_or_else(|| {
                    if instance.container_resource_id.is_empty() {
                        arc_display_name(instance)
                            .split('\\')
                            .next()
                            .unwrap_or_default()
                            .to_string()
                    } else {
                        last_segment(&instance.container_resource_id).to_string()
                    }
                });
            if host.is_empty() {
                continue;
            }
            let candidates = match &machine {
                Some(m) => host_candidates(m),
                None => vec![host.clone()],
            };
            result.discoveries.push(arc_instance_to_discovery(
                account,
                subscription,
                instance,
                &host,
                candidates,
            ));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::token_flow::{HttpResponse, TokenFlowError};
    use async_trait::async_trait;
    use chrono::Utc;
    use sqlly_core::ConnectionManagementTree;
    use std::sync::Mutex;

    /// Scripted ARM: exact-URL routes, recording every GET.
    struct FakeArm {
        routes: Vec<(String, HttpResponse)>,
        seen: Mutex<Vec<String>>,
    }

    impl FakeArm {
        fn new(routes: Vec<(String, u16, &str)>) -> Self {
            Self {
                routes: routes
                    .into_iter()
                    .map(|(url, status, body)| (url, HttpResponse::new(status, body)))
                    .collect(),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl HttpTransport for FakeArm {
        async fn post_form(
            &self,
            _url: &str,
            _form: &[(&str, &str)],
        ) -> Result<HttpResponse, TokenFlowError> {
            Err(TokenFlowError::Transport("not used".into()))
        }

        async fn get_with_bearer(
            &self,
            url: &str,
            _access_token: &str,
        ) -> Result<HttpResponse, TokenFlowError> {
            self.seen.lock().unwrap().push(url.to_string());
            self.routes
                .iter()
                .find(|(u, _)| u == url)
                .map(|(_, r)| r.clone())
                .ok_or_else(|| TokenFlowError::Transport(format!("no route for {url}")))
        }
    }

    fn list_url(sub: &str) -> String {
        format!(
            "{ARM_BASE}/subscriptions/{sub}/providers/Microsoft.AzureArcData/sqlServerInstances?api-version={ARC_DATA_API_VERSION}"
        )
    }

    fn machine_id(sub: &str, name: &str) -> String {
        format!(
            "/subscriptions/{sub}/resourceGroups/rg-onprem/providers/Microsoft.HybridCompute/machines/{name}"
        )
    }

    fn machine_url(sub: &str, name: &str) -> String {
        format!(
            "{ARM_BASE}{}?api-version={HYBRID_COMPUTE_API_VERSION}",
            machine_id(sub, name)
        )
    }

    fn instance_json(sub: &str, machine: &str, instance: &str, ports: &str) -> String {
        format!(
            r#"{{"id":"/subscriptions/{sub}/resourceGroups/rg-onprem/providers/Microsoft.AzureArcData/sqlServerInstances/{machine}_{instance}","name":"{machine}_{instance}","location":"eastus","type":"Microsoft.AzureArcData/sqlServerInstances","properties":{{"containerResourceId":"{}","instanceName":"{instance}","version":"SQL Server 2025","edition":"Enterprise","status":"Connected","tcpStaticPorts":"{ports}","tcpDynamicPorts":"","azureDefenderStatus":"Protected"}}}}"#,
            machine_id(sub, machine)
        )
    }

    fn account() -> EntraAccountProfile {
        EntraAccountProfile::new("me@contoso.com", "tenant", "home", None, Utc::now())
    }

    fn subscription(id: &str) -> AzureSubscription {
        AzureSubscription {
            account_id: account().id,
            subscription_id: id.into(),
            display_name: format!("Sub {id}"),
            tenant_id: Some("tenant".into()),
            state: Some("Enabled".into()),
        }
    }

    #[test]
    fn parses_instance_page_with_next_link() {
        let body = format!(
            r#"{{"value":[{}],"nextLink":"{ARM_BASE}/next?page=2"}}"#,
            instance_json("s1", "SQLBOX", "MSSQLSERVER", "1433")
        );
        let page = parse_arc_sql_instances("s1", &body).unwrap();
        assert_eq!(
            page.next_link.as_deref(),
            Some("https://management.azure.com/next?page=2")
        );
        let i = &page.instances[0];
        assert_eq!(i.instance_name, "MSSQLSERVER");
        assert_eq!(i.resource_group, "rg-onprem");
        assert_eq!(i.container_resource_id, machine_id("s1", "SQLBOX"));
        assert_eq!(i.version.as_deref(), Some("SQL Server 2025"));
        assert_eq!(i.static_port, Some(1433));
        assert_eq!(i.status.as_deref(), Some("Connected"));
    }

    #[test]
    fn parse_rebuilds_bare_machine_name_and_defaults_instance() {
        let body = r#"{"value":[{"id":"/subscriptions/s1/resourceGroups/rg/providers/Microsoft.AzureArcData/sqlServerInstances/box","name":"box","location":"westus","properties":{"containerResourceId":"box"}}]}"#;
        let page = parse_arc_sql_instances("s1", body).unwrap();
        let i = &page.instances[0];
        assert_eq!(i.instance_name, DEFAULT_INSTANCE_NAME);
        assert_eq!(
            i.container_resource_id,
            "/subscriptions/s1/resourceGroups/rg/providers/Microsoft.HybridCompute/machines/box"
        );
        assert!(page.next_link.is_none());
        assert!(parse_arc_sql_instances("s1", "not json").is_err());
    }

    #[test]
    fn server_string_for_default_named_and_port() {
        assert_eq!(
            arc_server_string("sql.corp.local", "MSSQLSERVER", None),
            "sql.corp.local"
        );
        assert_eq!(
            arc_server_string("sql.corp.local", "mssqlserver", Some(1433)),
            "sql.corp.local"
        );
        assert_eq!(
            arc_server_string("sql.corp.local", "MSSQLSERVER", Some(14330)),
            "sql.corp.local,14330"
        );
        assert_eq!(
            arc_server_string("sql.corp.local", "SALES", None),
            "sql.corp.local\\SALES"
        );
        assert_eq!(
            arc_server_string("sql.corp.local", "SALES", Some(50001)),
            "sql.corp.local\\SALES,50001"
        );
        assert_eq!(first_port("0, 1500"), Some(1500));
        assert_eq!(first_port(""), None);
    }

    #[test]
    fn machine_host_prefers_dns_fqdn_then_machine_fqdn_then_name() {
        assert_eq!(
            parse_machine_host(r#"{"name":"BOX","properties":{"dnsFqdn":"box.corp.local","machineFqdn":"box.other"}}"#).as_deref(),
            Some("box.corp.local")
        );
        assert_eq!(
            parse_machine_host(
                r#"{"name":"BOX","properties":{"dnsFqdn":"","machineFqdn":"box.other"}}"#
            )
            .as_deref(),
            Some("box.other")
        );
        assert_eq!(
            parse_machine_host(r#"{"name":"BOX","properties":{}}"#).as_deref(),
            Some("BOX")
        );
    }

    #[tokio::test]
    async fn discover_follows_paging_resolves_hosts_once_and_soft_fails() {
        let page2 = format!(
            "{ARM_BASE}/subscriptions/s1/providers/Microsoft.AzureArcData/sqlServerInstances?api-version={ARC_DATA_API_VERSION}&$skiptoken=2"
        );
        let page1_body = format!(
            r#"{{"value":[{}],"nextLink":"{page2}"}}"#,
            instance_json("s1", "SQLBOX", "MSSQLSERVER", "1433")
        );
        let page2_body = format!(
            r#"{{"value":[{}]}}"#,
            instance_json("s1", "SQLBOX", "SALES", "")
        );
        let fake = FakeArm::new(vec![
            (list_url("s1"), 200, &page1_body),
            (page2.clone(), 200, &page2_body),
            (
                machine_url("s1", "SQLBOX"),
                200,
                r#"{"name":"SQLBOX","properties":{"dnsFqdn":"sqlbox.corp.contoso.com"}}"#,
            ),
            (
                list_url("s2"),
                403,
                r#"{"error":{"code":"AuthorizationFailed","message":"no read"}}"#,
            ),
            (
                list_url("s3"),
                409,
                r#"{"error":{"code":"MissingSubscriptionRegistration","message":"x"}}"#,
            ),
        ]);
        let client = ArcDiscoveryClient::new(fake);
        let subs = [subscription("s1"), subscription("s2"), subscription("s3")];
        let result = client.discover(&account(), &subs, "AT").await;

        assert_eq!(result.denied_subscriptions, 1);
        assert_eq!(result.failed_subscriptions, 0);
        let servers: Vec<_> = result
            .discoveries
            .iter()
            .map(|d| d.server_fqdn.as_str())
            .collect();
        assert_eq!(
            servers,
            ["sqlbox.corp.contoso.com", "sqlbox.corp.contoso.com\\SALES"]
        );
        assert_eq!(result.discoveries[1].server_name, "SQLBOX\\SALES");
        assert!(
            result
                .discoveries
                .iter()
                .all(|d| d.is_arc() && d.database_name == "master")
        );
        let seen = client.transport.seen.lock().unwrap().clone();
        assert_eq!(
            seen.iter().filter(|u| u.contains("HybridCompute")).count(),
            1
        );
    }

    const SAMPLE_MACHINE: &str = r#"{
        "name": "FLA-CER-01",
        "properties": {
            "dnsFqdn": "FLA-CER-01.corp.contoso.com",
            "machineFqdn": "FLA-CER-01.corp.contoso.com",
            "osProfile": { "computerName": "FLA-CER-01" },
            "networkProfile": { "networkInterfaces": [
                { "ipAddresses": [
                    { "address": "fe80::1c2b:3a4d:5e6f:7a8b", "ipAddressVersion": "IPv6", "subnet": { "addressPrefix": "fe80::/64" } },
                    { "address": "203.0.113.7", "ipAddressVersion": "IPv4", "subnet": { "addressPrefix": "203.0.113.0/24" } },
                    { "address": "10.20.30.41", "ipAddressVersion": "IPv4", "subnet": { "addressPrefix": "10.20.30.0/24" } }
                ] },
                { "ipAddresses": [
                    { "address": "169.254.10.2", "ipAddressVersion": "IPv4" },
                    { "address": "127.0.0.1", "ipAddressVersion": "IPv4" },
                    { "address": "2001:db8::5", "ipAddressVersion": "IPv6" },
                    { "address": "not-an-ip" },
                    { "address": "10.20.30.41", "ipAddressVersion": "IPv4" }
                ] }
            ] }
        }
    }"#;

    #[test]
    fn parses_machine_names_and_addresses() {
        let m = parse_machine(SAMPLE_MACHINE).unwrap();
        assert_eq!(m.fqdn.as_deref(), Some("FLA-CER-01.corp.contoso.com"));
        assert_eq!(m.short_name.as_deref(), Some("FLA-CER-01"));
        assert_eq!(m.ip_addresses.len(), 8);
        assert_eq!(
            parse_machine(r#"{"name":"BOX"}"#)
                .unwrap()
                .ip_addresses
                .len(),
            0
        );
    }

    #[test]
    fn candidates_order_names_then_private_v4_and_drop_unusable() {
        let m = parse_machine(SAMPLE_MACHINE).unwrap();
        assert_eq!(
            host_candidates(&m),
            [
                "FLA-CER-01.corp.contoso.com",
                "FLA-CER-01",
                "10.20.30.41",
                "203.0.113.7",
                "2001:db8::5",
            ]
        );
    }

    #[test]
    fn non_engine_services_are_filtered() {
        let mut i = parse_arc_sql_instances(
            "s1",
            &format!(
                r#"{{"value":[{}]}}"#,
                instance_json("s1", "BOX", "SSRS", "")
            ),
        )
        .unwrap()
        .instances
        .remove(0);
        assert!(!i.is_engine(), "SSRS by name when serviceType is absent");
        i.instance_name = "MSSQLSERVER01".into();
        assert!(i.is_engine());
        i.service_type = Some("PBIRS".into());
        assert!(!i.is_engine(), "serviceType wins over the name");
        i.service_type = Some("Engine".into());
        i.instance_name = "SSRS".into();
        assert!(i.is_engine());
    }

    #[tokio::test]
    async fn discover_skips_reporting_services_and_stores_candidates() {
        let body = format!(
            r#"{{"value":[{},{}]}}"#,
            instance_json("s1", "FLA-CER-01", "MSSQLSERVER01", ""),
            instance_json("s1", "FLA-CER-01", "SSRS", "")
        );
        let fake = FakeArm::new(vec![
            (list_url("s1"), 200, &body),
            (machine_url("s1", "FLA-CER-01"), 200, SAMPLE_MACHINE),
        ]);
        let result = ArcDiscoveryClient::new(fake)
            .discover(&account(), &[subscription("s1")], "AT")
            .await;
        assert_eq!(result.discoveries.len(), 1);
        let host = result.discoveries[0].arc_host.as_ref().unwrap();
        assert_eq!(host.machine_name, "FLA-CER-01");
        assert_eq!(host.instance_name, "MSSQLSERVER01");
        assert_eq!(host.candidates[2], "10.20.30.41");
    }

    #[tokio::test]
    async fn machine_lookup_failure_falls_back_to_machine_name() {
        let body = format!(
            r#"{{"value":[{}]}}"#,
            instance_json("s1", "BOX", "MSSQLSERVER", "1533")
        );
        let fake = FakeArm::new(vec![
            (list_url("s1"), 200, &body),
            (machine_url("s1", "BOX"), 403, "{}"),
        ]);
        let result = ArcDiscoveryClient::new(fake)
            .discover(&account(), &[subscription("s1")], "AT")
            .await;
        assert_eq!(result.discoveries[0].server_fqdn, "BOX,1533");
    }

    #[tokio::test]
    async fn next_link_off_arm_is_not_followed() {
        let body = format!(
            r#"{{"value":[{}],"nextLink":"https://evil.example/steal"}}"#,
            instance_json("s1", "BOX", "MSSQLSERVER", "")
        );
        let fake = FakeArm::new(vec![(list_url("s1"), 200, &body)]);
        let client = ArcDiscoveryClient::new(fake);
        let result = client
            .discover(&account(), &[subscription("s1")], "AT")
            .await;
        assert_eq!(result.discoveries.len(), 1);
        assert!(
            !client
                .transport
                .seen
                .lock()
                .unwrap()
                .iter()
                .any(|u| u.contains("evil"))
        );
    }

    fn azure_sql_row(sub: &str, server: &str) -> AzureSqlDiscovery {
        AzureSqlDiscovery {
            account_id: account().id.0,
            username: "me@contoso.com".into(),
            tenant_id: "tenant".into(),
            subscription_id: sub.into(),
            subscription_name: Some(format!("Sub {sub}")),
            resource_group: "rg".into(),
            server_id: format!(
                "/subscriptions/{sub}/resourceGroups/rg/providers/Microsoft.Sql/servers/{server}"
            ),
            server_name: server.into(),
            server_fqdn: format!("{server}.database.windows.net"),
            location: "eastus".into(),
            database_id: format!(
                "/subscriptions/{sub}/resourceGroups/rg/providers/Microsoft.Sql/servers/{server}/databases/db"
            ),
            database_name: "db".into(),
            service_tier: None,
            status: None,
            linked_profile_id: None,
            kind: AzureDiscoveryKind::AzureSql,
            arc_host: None,
        }
    }

    #[test]
    fn merge_dedupes_and_groups_arc_under_same_subscription() {
        let page = parse_arc_sql_instances(
            "s1",
            &format!(
                r#"{{"value":[{}]}}"#,
                instance_json("s1", "BOX", "MSSQLSERVER", "")
            ),
        )
        .unwrap();
        let arc = arc_instance_to_discovery(
            &account(),
            &subscription("s1"),
            &page.instances[0],
            "box.corp",
            vec!["box.corp".into()],
        );
        let merged = merge_discoveries(vec![azure_sql_row("s1", "srv")], vec![arc.clone(), arc]);
        assert_eq!(merged.len(), 2);

        let tree = ConnectionManagementTree::from_azure_discoveries(&merged);
        let subs: Vec<_> = tree
            .nodes
            .iter()
            .filter(|n| n.kind == sqlly_core::ConnectionManagementNodeKind::AzureSubscription)
            .collect();
        assert_eq!(
            subs.len(),
            1,
            "Arc and Azure SQL share the subscription node"
        );
        let servers: Vec<_> = tree
            .nodes
            .iter()
            .filter(|n| n.kind == sqlly_core::ConnectionManagementNodeKind::AzureSqlServer)
            .collect();
        assert_eq!(servers.len(), 2);
        assert!(
            servers
                .iter()
                .all(|s| s.parent.as_ref() == Some(&subs[0].id))
        );
        let arc_db = tree
            .nodes
            .iter()
            .find(|n| {
                n.resource_id
                    .as_deref()
                    .is_some_and(|r| r.contains("AzureArcData"))
                    && n.kind == sqlly_core::ConnectionManagementNodeKind::AzureDatabase
            })
            .unwrap();
        assert!(arc_db.badges.iter().any(|b| b == "Azure Arc"));
    }
}
