//! Azure Monitor metrics, Azure Advisor recommendations and the diagnostic
//! log tables of a cluster: what to ask Azure for, and how to read the
//! reply. The caller sends the requests.

mod arm;
mod catalog;
mod logs;

pub use arm::{
    Advice, AdviceList, ClusterResource, Point, Series, advice_url, clusters_url, find_cluster,
    find_workspace, is_workspace, metrics_url, next_link, parse_advice, parse_metrics,
    parse_subscriptions, subscriptions_url, tables_url, workspaces_url,
};
pub use catalog::{Aggregation, Concern, METRICS, Metric, MetricGroup, Unit, Window};
pub use logs::{LogQuery, Workspace, log_query};

use sqlly_core::KustoEndpoint;
use sqlly_core::kusto_endpoint::KustoCloud;

/// A resource name that cannot change the path it is put in.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '(' | ')'))
}

/// The Azure cloud a cluster lives in, which decides the only host its
/// management token may be sent to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cloud {
    Public,
    China,
    UsGovernment,
}

/// Where a cluster's metrics are, by its address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Home {
    Azure(Cloud),
    /// A Fabric eventhouse: not an Azure resource, so no Azure Monitor.
    Fabric,
    /// A local emulator, or an address that is not a cluster.
    None,
}

impl Home {
    pub fn of(server: &str) -> Self {
        let Ok(endpoint) = KustoEndpoint::parse(server) else {
            return Self::None;
        };
        if !endpoint.accepts_token() {
            return Self::None;
        }
        let ends = |suffix: &str| endpoint.host.ends_with(suffix);
        if ends(".kusto.windows.net") || ends(".kustomfa.windows.net") {
            Self::Azure(Cloud::Public)
        } else if ends(".kusto.chinacloudapi.cn") {
            Self::Azure(Cloud::China)
        } else if ends(".kusto.usgovcloudapi.net") {
            Self::Azure(Cloud::UsGovernment)
        } else if ends(".fabric.microsoft.com") || ends(".kusto.data.microsoft.com") {
            Self::Fabric
        } else {
            Self::None
        }
    }
}

impl Cloud {
    /// `None` for a cloud whose management host is not known here.
    pub fn of(cloud: KustoCloud) -> Option<Self> {
        match cloud {
            KustoCloud::Public => Some(Self::Public),
            KustoCloud::China => Some(Self::China),
            KustoCloud::UsGovernment => Some(Self::UsGovernment),
            _ => None,
        }
    }

    pub fn management_host(self) -> &'static str {
        match self {
            Self::Public => "management.azure.com",
            Self::China => "management.chinacloudapi.cn",
            Self::UsGovernment => "management.usgovcloudapi.net",
        }
    }

    pub fn portal(self) -> &'static str {
        match self {
            Self::Public => "https://portal.azure.com",
            Self::China => "https://portal.azure.cn",
            Self::UsGovernment => "https://portal.azure.us",
        }
    }

    /// Whether `url` is on this cloud's management host over HTTPS. Checked
    /// before every request that carries a token.
    pub fn is_management_url(self, url: &str) -> bool {
        url::Url::parse(url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some(self.management_host())
                && url.port_or_known_default() == Some(443)
                && url.username().is_empty()
                && url.password().is_none()
        })
    }

    /// The portal's list of clusters, for when the cluster's own page is
    /// not known.
    pub fn clusters_page(self) -> String {
        format!(
            "{}/#view/HubsExtension/BrowseResource/resourceType/Microsoft.Kusto%2Fclusters",
            self.portal()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cluster_address_picks_its_own_cloud() {
        for (server, home) in [
            ("https://help.kusto.windows.net", Home::Azure(Cloud::Public)),
            ("c.kusto.chinacloudapi.cn", Home::Azure(Cloud::China)),
            (
                "c.kusto.usgovcloudapi.net",
                Home::Azure(Cloud::UsGovernment),
            ),
            ("https://t.z1.kusto.fabric.microsoft.com", Home::Fabric),
            ("http://localhost:8080", Home::None),
            ("https://kusto.windows.net.evil.example", Home::None),
        ] {
            assert_eq!(Home::of(server), home, "{server}");
        }
    }

    #[test]
    fn the_token_is_asked_for_the_host_it_is_sent_to() {
        for cloud in KustoCloud::ALL {
            assert_eq!(
                Cloud::of(cloud).map(Cloud::management_host),
                cloud.management_host(),
                "{cloud:?}"
            );
        }
    }

    #[test]
    fn a_token_goes_only_to_the_clouds_own_management_host() {
        let public = Cloud::Public;
        assert!(public.is_management_url("https://management.azure.com/subscriptions?x=1"));
        for url in [
            "http://management.azure.com/subscriptions",
            "https://management.azure.com.evil.example/",
            "https://evil.example/management.azure.com",
            "https://management.azure.com@evil.example/",
            "https://user@management.azure.com/",
            "https://management.azure.com:8443/",
            "https://management.usgovcloudapi.net/subscriptions",
            "",
        ] {
            assert!(!public.is_management_url(url), "{url}");
        }
        assert!(Cloud::China.is_management_url("https://management.chinacloudapi.cn/x"));
    }
}
