//! Azure Resource Manager requests and replies.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;
use sqlly_core::KustoEndpoint;
use sqlly_core::kusto_monitor::ArmScope;

use super::{Aggregation, Cloud, METRICS, Window, plain};

const SUBSCRIPTIONS_API: &str = "2022-12-01";
const CLUSTERS_API: &str = "2023-08-15";
const METRICS_API: &str = "2023-10-01";
const ADVISOR_API: &str = "2026-10-01";
/// Earlier versions do not list the Auxiliary plan among a table's plans.
const LOG_ANALYTICS_API: &str = "2026-03-01";

/// A cluster's Azure resource, from its resource id. Every part is checked,
/// so an id can only ever address one cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterResource {
    pub subscription: String,
    pub resource_group: String,
    pub name: String,
}

impl ClusterResource {
    pub fn parse(id: &str) -> Option<Self> {
        let parts: Vec<&str> = id.trim().trim_matches('/').split('/').collect();
        let [
            subs,
            sub,
            groups,
            group,
            providers,
            provider,
            clusters,
            name,
        ] = parts.as_slice()
        else {
            return None;
        };
        let keys = [
            (subs, "subscriptions"),
            (groups, "resourceGroups"),
            (providers, "providers"),
            (provider, "Microsoft.Kusto"),
            (clusters, "clusters"),
        ];
        (keys
            .iter()
            .all(|(got, want)| got.eq_ignore_ascii_case(want))
            && uuid::Uuid::parse_str(sub).is_ok()
            && plain(group)
            && plain(name))
        .then(|| Self {
            subscription: (*sub).to_string(),
            resource_group: (*group).to_string(),
            name: (*name).to_string(),
        })
    }

    pub fn id(&self) -> String {
        format!(
            "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Kusto/clusters/{}",
            self.subscription, self.resource_group, self.name
        )
    }

    /// A page of this cluster in the portal: `overview` or `metrics`.
    pub fn portal_page(&self, cloud: Cloud, page: &str) -> String {
        format!("{}/#resource{}/{page}", cloud.portal(), self.id())
    }
}

fn arm(cloud: Cloud, path: &str, api: &str, query: &[(&str, &str)]) -> String {
    let base = format!("https://{}{path}", cloud.management_host());
    match url::Url::parse(&base) {
        Ok(mut url) => {
            url.query_pairs_mut()
                .append_pair("api-version", api)
                .extend_pairs(query);
            url.into()
        }
        // Not a management URL, so the token guard refuses it.
        Err(_) => String::new(),
    }
}

pub fn subscriptions_url(cloud: Cloud) -> String {
    arm(cloud, "/subscriptions", SUBSCRIPTIONS_API, &[])
}

/// `subscription` must be a subscription id, as [`parse_subscriptions`]
/// returns.
pub fn clusters_url(cloud: Cloud, subscription: &str) -> String {
    let path = format!("/subscriptions/{subscription}/providers/Microsoft.Kusto/clusters");
    arm(cloud, &path, CLUSTERS_API, &[])
}

/// The Log Analytics workspaces of a subscription.
pub fn workspaces_url(cloud: Cloud, subscription: &str) -> String {
    let path =
        format!("/subscriptions/{subscription}/providers/Microsoft.OperationalInsights/workspaces");
    arm(cloud, &path, LOG_ANALYTICS_API, &[])
}

/// The tables of a workspace, with their plans.
pub fn tables_url(cloud: Cloud, workspace: &ArmScope) -> String {
    let path = format!("{}/tables", workspace.path());
    arm(cloud, &path, LOG_ANALYTICS_API, &[])
}

/// The resource of the workspace whose ID is `id`, on this page of a
/// workspace list.
pub fn find_workspace(body: &Value, id: &str) -> Option<ArmScope> {
    items(body)
        .find(|item| {
            text(item.pointer("/properties/customerId"))
                .is_some_and(|found| found.eq_ignore_ascii_case(id))
        })
        .and_then(|item| ArmScope::parse(&text(item.get("id"))?).ok())
        .filter(is_workspace)
}

/// Whether a resource is a Log Analytics workspace.
pub fn is_workspace(scope: &ArmScope) -> bool {
    scope.resource.as_ref().is_some_and(|(kind, _)| {
        kind.eq_ignore_ascii_case("microsoft.operationalinsights/workspaces")
    })
}

/// Every metric read with `aggregation`, over `window` ending at `now`.
pub fn metrics_url(
    cloud: Cloud,
    cluster: &ClusterResource,
    aggregation: Aggregation,
    window: Window,
    now: DateTime<Utc>,
) -> String {
    let names: Vec<&str> = METRICS
        .iter()
        .filter(|m| m.aggregation() == aggregation)
        .map(|m| m.id())
        .collect();
    let names = names.join(",");
    let text = |t: DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Secs, true);
    let timespan = format!(
        "{}/{}",
        text(now - chrono::Duration::hours(window.hours())),
        text(now)
    );
    arm(
        cloud,
        &format!("{}/providers/Microsoft.Insights/metrics", cluster.id()),
        METRICS_API,
        &[
            ("metricnames", names.as_str()),
            ("aggregation", aggregation.id()),
            ("timespan", timespan.as_str()),
            ("interval", window.grain()),
            ("AutoAdjustTimegrain", "true"),
        ],
    )
}

/// Every recommendation in the cluster's subscription; [`parse_advice`]
/// keeps the cluster's own.
pub fn advice_url(cloud: Cloud, cluster: &ClusterResource) -> String {
    let path = format!(
        "/subscriptions/{}/providers/Microsoft.Advisor/recommendations",
        cluster.subscription
    );
    arm(cloud, &path, ADVISOR_API, &[])
}

/// The next page of a list, only when it is on the same management host.
pub fn next_link(cloud: Cloud, body: &Value) -> Option<String> {
    let link = body.get("nextLink")?.as_str()?.trim();
    cloud.is_management_url(link).then(|| link.to_string())
}

fn items(body: &Value) -> impl Iterator<Item = &Value> {
    body.get("value")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn text(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

pub fn parse_subscriptions(body: &Value) -> Vec<String> {
    items(body)
        .filter_map(|item| text(item.get("subscriptionId")))
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .collect()
}

/// One address for the names a cluster answers to: its ingestion endpoint
/// and its MFA endpoint are the same resource.
fn canonical_host(server: &str) -> Option<String> {
    let host = KustoEndpoint::parse(server).ok()?.host;
    let host = host.strip_prefix("ingest-").unwrap_or(&host);
    Some(host.replace(".kustomfa.windows.net", ".kusto.windows.net"))
}

/// The cluster on this page of a cluster list whose query address is
/// `server`.
pub fn find_cluster(body: &Value, server: &str) -> Option<ClusterResource> {
    let wanted = canonical_host(server)?;
    items(body)
        .find(|item| {
            text(item.pointer("/properties/uri"))
                .and_then(|uri| canonical_host(&uri))
                .is_some_and(|host| host == wanted)
        })
        .and_then(|item| ClusterResource::parse(&text(item.get("id"))?))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub at: DateTime<Utc>,
    /// `None` when Azure Monitor has no sample here. Not zero.
    pub value: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Series {
    /// The metric's name in the API.
    pub id: String,
    pub points: Vec<Point>,
    /// Azure's reason for not returning this one metric.
    pub error: Option<String>,
}

impl Series {
    pub fn latest(&self) -> Option<f64> {
        self.points.iter().rev().find_map(|p| p.value)
    }

    pub fn maximum(&self) -> Option<f64> {
        self.points
            .iter()
            .filter_map(|p| p.value)
            .max_by(f64::total_cmp)
    }
}

pub fn parse_metrics(body: &Value, aggregation: Aggregation) -> Vec<Series> {
    items(body)
        .filter_map(|item| {
            let id = text(item.pointer("/name/value"))?;
            let error = text(item.get("errorCode"))
                .filter(|code| !code.eq_ignore_ascii_case("Success"))
                .map(|code| text(item.get("errorMessage")).unwrap_or(code));
            // No dimension is asked for, so there is one series.
            let points = item
                .pointer("/timeseries/0/data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|point| {
                    let at = DateTime::parse_from_rfc3339(point.get("timeStamp")?.as_str()?);
                    Some(Point {
                        at: at.ok()?.with_timezone(&Utc),
                        value: point.get(aggregation.id()).and_then(Value::as_f64),
                    })
                })
                .collect();
            Some(Series { id, points, error })
        })
        .collect()
}

/// One Azure Advisor recommendation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Advice {
    pub category: Option<String>,
    pub impact: Option<String>,
    pub problem: Option<String>,
    pub solution: Option<String>,
    /// The database it is about, when not the whole cluster.
    pub database: Option<String>,
    pub learn_more: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdviceList {
    pub items: Vec<Advice>,
    /// More pages were left unread.
    pub partial: bool,
}

/// The recommendations on this page about `cluster` or one of its databases.
pub fn parse_advice(body: &Value, cluster: &ClusterResource) -> Vec<Advice> {
    let id = cluster.id().to_lowercase();
    items(body)
        .filter_map(|item| {
            let properties = item.get("properties")?;
            let about = text(properties.pointer("/resourceMetadata/resourceId"))
                .or_else(|| text(item.get("id")))?;
            // `/adx1` must not match `/adx10`.
            let lower = about.to_lowercase();
            let rest = lower.strip_prefix(&id)?;
            if !(rest.is_empty() || rest.starts_with('/')) {
                return None;
            }
            // `/subscriptions/…/clusters/{name}/databases/{database}`
            let mut below = about.split('/').skip(9);
            let database = below
                .next()
                .filter(|kind| kind.eq_ignore_ascii_case("databases"))
                .and_then(|_| below.next())
                .map(str::to_string);
            let short = |name: &str| text(properties.pointer(&format!("/shortDescription/{name}")));
            Some(Advice {
                category: text(properties.get("category")),
                impact: text(properties.get("impact")),
                problem: short("problem"),
                solution: short("solution"),
                database,
                learn_more: text(properties.get("learnMoreLink"))
                    .filter(|link| link.starts_with("https://")),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SUB: &str = "a5481ee1-95df-47d0-85d4-dd3f0dfa19bc";

    fn cluster() -> ClusterResource {
        ClusterResource {
            subscription: SUB.into(),
            resource_group: "rg".into(),
            name: "adx1".into(),
        }
    }

    #[test]
    fn a_resource_id_addresses_one_cluster_or_nothing() {
        assert_eq!(ClusterResource::parse(&cluster().id()), Some(cluster()));
        assert_eq!(
            ClusterResource::parse(&cluster().id().to_lowercase()),
            Some(cluster())
        );
        for id in [
            format!("/subscriptions/{SUB}/resourceGroups/../providers/Microsoft.Kusto/clusters/x"),
            format!(
                "/subscriptions/{SUB}/resourceGroups/rg/providers/Microsoft.Kusto/clusters/x?y"
            ),
            format!("/subscriptions/{SUB}/resourceGroups/rg/providers/Microsoft.Sql/servers/x"),
            "/subscriptions/me/resourceGroups/rg/providers/Microsoft.Kusto/clusters/x".into(),
            String::new(),
        ] {
            assert_eq!(ClusterResource::parse(&id), None, "{id}");
        }
    }

    #[test]
    fn requests_stay_on_the_clouds_management_host() {
        let now = DateTime::from_timestamp(1_798_106_400, 0).unwrap();
        for cloud in [Cloud::Public, Cloud::China, Cloud::UsGovernment] {
            let metrics = metrics_url(cloud, &cluster(), Aggregation::Average, Window::Hour, now);
            assert!(
                metrics.contains("CPU%2CCacheUtilizationFactor"),
                "{metrics}"
            );
            assert!(metrics.contains("interval=PT1M"), "{metrics}");
            for url in [
                metrics,
                subscriptions_url(cloud),
                clusters_url(cloud, SUB),
                advice_url(cloud, &cluster()),
            ] {
                assert!(cloud.is_management_url(&url), "{url}");
            }
        }
        let next = |link: &str| next_link(Cloud::Public, &json!({ "nextLink": link }));
        assert!(next("https://management.azure.com/x?$skiptoken=1").is_some());
        assert_eq!(next("https://management.azure.com.evil.example/x"), None);
        assert_eq!(next("https://management.chinacloudapi.cn/x"), None);
    }

    #[test]
    fn a_cluster_is_found_by_its_address_not_its_name() {
        let body = json!({"value": [
            {"id": "bad", "properties": {}},
            {"id": cluster().id().replace("adx1", "adx1b"),
             "properties": {"uri": "https://adx1.eastus.kusto.windows.net"}},
            {"id": cluster().id(),
             "properties": {"uri": "https://adx1.westeurope.kusto.windows.net"}},
        ]});
        for server in [
            "https://ADX1.westeurope.kusto.windows.net/Db",
            "https://ingest-adx1.westeurope.kusto.windows.net",
        ] {
            assert_eq!(find_cluster(&body, server), Some(cluster()), "{server}");
        }
        assert_eq!(find_cluster(&body, "https://help.kusto.windows.net"), None);
    }

    #[test]
    fn a_gap_in_a_metric_stays_a_gap() {
        let body = json!({"value": [
            {"name": {"value": "CPU"}, "errorCode": "Success", "timeseries": [{"data": [
                {"timeStamp": "2026-12-27T10:00:00Z", "average": 40.0},
                {"timeStamp": "2026-12-27T10:01:00Z"},
            ]}]},
            {"name": {"value": "KeepAlive"}, "timeseries": []},
            {"name": {"value": "BatchSize"}, "errorCode": "InvalidMetric",
             "errorMessage": "not here", "timeseries": []},
        ]});
        let reply = parse_metrics(&body, Aggregation::Average);
        assert_eq!(reply[0].points[1].value, None);
        assert_eq!(reply[0].latest(), Some(40.0));
        assert_eq!((reply[1].latest(), &reply[1].error), (None, &None));
        assert_eq!(reply[2].error.as_deref(), Some("not here"));
    }

    #[test]
    fn advice_is_only_about_this_cluster() {
        let about = |id: String| {
            json!({"properties": {
                "category": "Cost", "impact": "High",
                "learnMoreLink": "javascript:alert(1)",
                "shortDescription": {"problem": "p", "solution": "s"},
                "resourceMetadata": {"resourceId": id}}})
        };
        let id = cluster().id();
        let body = json!({"value": [
            about(id.to_uppercase()),
            about(format!("{id}0")),
            about(format!("{id}/databases/Telemetry")),
        ]});
        let advice = parse_advice(&body, &cluster());
        assert_eq!(advice.len(), 2);
        assert_eq!(advice[0].database, None);
        assert_eq!(advice[0].learn_more, None);
        assert_eq!(advice[1].database.as_deref(), Some("Telemetry"));
    }
}
