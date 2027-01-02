//! Reads from Azure Resource Manager with the account the connection signs
//! in with. The token goes to the cluster's own cloud's management host and
//! nowhere else: every address is checked first, and redirects are not
//! followed.

use chrono::Utc;
use serde_json::Value;
use sqlly_core::{AuthenticationType, ConnectionProfile};
use sqlly_kusto::cost_warnings::WorkspaceName;
use sqlly_kusto::metrics::{
    self as model, AdviceList, Aggregation, Cloud, ClusterResource, Series, Window,
};
use sqlly_kusto::monitor::{TableSettings, read_table_settings};
use sqlly_services::security::token_cache::TokenCacheError;
use sqlly_services::security::token_flow::HttpTransport;

use crate::azure_firewall_flow::{account_id_from_binding, build_token_cache};
use crate::azure_http::ReqwestHttpTransport;
use crate::azure_keyring::KeyringTokenCacheStore;
use crate::azure_registry::EntraAccountRegistryStore;

/// Pages of one list that are read. More than this and the list says it is
/// only part.
const MAX_PAGES: usize = 20;
/// Subscriptions searched at the same time.
const SEARCHES: usize = 8;
const MAX_MESSAGE_CHARS: usize = 400;

/// Why Azure gave nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The connection does not sign in with an account SQLLY holds.
    NoAccount,
    SignInAgain,
    /// The account may not read this in Azure. Azure's own words.
    Denied(String),
    /// None of the subscriptions the account can see has the cluster.
    /// `unread` of them could not be searched.
    NotFound {
        searched: usize,
        unread: usize,
    },
    Failed(String),
}

#[cfg(not(target_arch = "wasm32"))]
pub fn transport() -> Result<ReqwestHttpTransport, Problem> {
    ReqwestHttpTransport::without_redirects().map_err(|e| Problem::Failed(e.to_string()))
}

/// The browser build has no way to call Azure; its transport says so.
#[cfg(target_arch = "wasm32")]
pub fn transport() -> Result<ReqwestHttpTransport, Problem> {
    ReqwestHttpTransport::build_default().map_err(|e| Problem::Failed(e.to_string()))
}

fn stopped_offline() -> Result<(), Problem> {
    crate::azure_http::stopped_offline().map_or(Ok(()), |why| Err(Problem::Failed(why)))
}

/// A management token for the account this connection is bound to. Never
/// another account's: that would show one tenant's data under another's
/// connection.
pub async fn token(
    profile: &ConnectionProfile,
    transport: ReqwestHttpTransport,
) -> Result<String, Problem> {
    stopped_offline()?;
    let binding = match (&profile.authentication, &profile.entra_account) {
        (AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode, Some(binding)) => {
            binding
        }
        _ => return Err(Problem::NoAccount),
    };
    let registry =
        EntraAccountRegistryStore::at_default().map_err(|e| Problem::Failed(e.to_string()))?;
    let account = registry
        .find(&account_id_from_binding(&binding.account_id))
        .ok_or(Problem::NoAccount)?;
    let keyring =
        KeyringTokenCacheStore::new(crate::distribution::keychain_service!("SQLLY.entra"));
    build_token_cache(keyring, transport, &account.tenant_id)
        .valid_access_token(&account.token_cache_ref, Utc::now())
        .await
        .map(|token| token.access_token)
        .map_err(|error| match error {
            TokenCacheError::InteractiveSignInRequired => Problem::SignInAgain,
            other => Problem::Failed(other.to_string()),
        })
}

/// A management token for whichever Microsoft Entra sign-in the connection
/// uses, minted for `cloud`'s own management host.
pub async fn management_token(
    profile: &ConnectionProfile,
    cloud: Cloud,
    transport: ReqwestHttpTransport,
) -> Result<String, Problem> {
    stopped_offline()?;
    // The Azure CLI, a managed identity or a service principal.
    #[cfg(not(target_arch = "wasm32"))]
    if matches!(profile.authentication, AuthenticationType::Warehouse(_)) {
        return match sqlly_services::cloud_auth::azure::management_token_for_profile(profile).await
        {
            Ok(Some(token)) => Ok(token.value),
            Ok(None) => Err(Problem::NoAccount),
            Err(error) => Err(Problem::Failed(error.to_string())),
        };
    }
    // A browser account's tokens come from the public cloud's directory.
    if cloud != Cloud::Public {
        return Err(Problem::NoAccount);
    }
    token(profile, transport).await
}

async fn get<T: HttpTransport>(
    transport: &T,
    cloud: Cloud,
    url: &str,
    token: &str,
) -> Result<Value, Problem> {
    if !cloud.is_management_url(url) {
        return Err(Problem::Failed(String::new()));
    }
    let reply = transport
        .get_with_bearer(url, token)
        .await
        .map_err(|e| Problem::Failed(e.to_string()))?;
    match reply.status {
        200 => serde_json::from_str(&reply.body).map_err(|e| Problem::Failed(e.to_string())),
        401 => Err(Problem::SignInAgain),
        403 => Err(Problem::Denied(message(reply.status, &reply.body))),
        status => Err(Problem::Failed(message(status, &reply.body))),
    }
}

/// Azure's own error message, or the status when it gave none.
fn message(status: u16, body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|body| {
            let text = body.pointer("/error/message")?.as_str()?;
            Some(text.chars().take(MAX_MESSAGE_CHARS).collect())
        })
        .unwrap_or_else(|| format!("HTTP {status}"))
}

/// Walk a list. `each` returns false to stop early. True when pages were
/// left unread.
async fn pages<T: HttpTransport>(
    transport: &T,
    cloud: Cloud,
    first: String,
    token: &str,
    mut each: impl FnMut(&Value) -> bool,
) -> Result<bool, Problem> {
    let mut next = Some(first);
    for _ in 0..MAX_PAGES {
        let Some(url) = next.take() else {
            return Ok(false);
        };
        let body = get(transport, cloud, &url, token).await?;
        if !each(&body) {
            return Ok(false);
        }
        next = model::next_link(cloud, &body);
    }
    Ok(next.is_some())
}

/// The Azure resource of the cluster at `server`, among every subscription
/// the account can see.
pub async fn locate<T: HttpTransport>(
    transport: &T,
    cloud: Cloud,
    server: &str,
    token: &str,
) -> Result<ClusterResource, Problem> {
    search(transport, cloud, token, model::clusters_url, |body| {
        model::find_cluster(body, server)
    })
    .await
}

/// The first resource `find` recognises in the lists at `list`, one list for
/// each subscription the account can see.
async fn search<T: HttpTransport, R: Send>(
    transport: &T,
    cloud: Cloud,
    token: &str,
    list: fn(Cloud, &str) -> String,
    find: impl Fn(&Value) -> Option<R> + Send + Sync,
) -> Result<R, Problem> {
    let find = &find;
    let mut subscriptions = Vec::new();
    let more = pages(
        transport,
        cloud,
        model::subscriptions_url(cloud),
        token,
        |body| {
            subscriptions.extend(model::parse_subscriptions(body));
            true
        },
    )
    .await?;
    let mut unread = usize::from(more);
    for batch in subscriptions.chunks(SEARCHES) {
        let mut searches = Vec::with_capacity(batch.len());
        for subscription in batch {
            searches.push(async move {
                let mut found = None;
                let url = list(cloud, subscription);
                let result = pages(transport, cloud, url, token, |body| {
                    found = find(body);
                    found.is_none()
                })
                .await;
                (found, result)
            });
        }
        for (found, result) in futures::future::join_all(searches).await {
            if let Some(resource) = found {
                return Ok(resource);
            }
            // One subscription the account may not list must not hide the
            // resource in the next one.
            if !matches!(result, Ok(false)) {
                unread += 1;
            }
        }
    }
    Err(Problem::NotFound {
        searched: subscriptions.len(),
        unread,
    })
}

/// The tables of a Log Analytics workspace with their plans. A list that was
/// read only in part is an error: a billed table could be in the rest.
pub async fn table_plans<T: HttpTransport>(
    transport: &T,
    cloud: Cloud,
    workspace: &WorkspaceName,
    token: &str,
) -> Result<Vec<TableSettings>, Problem> {
    let resource = match workspace {
        WorkspaceName::Resource(resource) => resource.clone(),
        WorkspaceName::Id(id) => {
            search(transport, cloud, token, model::workspaces_url, |body| {
                model::find_workspace(body, id)
            })
            .await?
        }
    };
    let mut tables = Vec::new();
    let mut readable = true;
    let url = model::tables_url(cloud, &resource);
    let partial = pages(transport, cloud, url, token, |body| {
        match read_table_settings(body) {
            Some(page) => tables.extend(page),
            None => readable = false,
        }
        readable
    })
    .await?;
    if partial || !readable {
        return Err(Problem::Failed(String::new()));
    }
    Ok(tables)
}

pub async fn metrics<T: HttpTransport>(
    transport: &T,
    cloud: Cloud,
    cluster: &ClusterResource,
    aggregation: Aggregation,
    window: Window,
    token: &str,
) -> Result<Vec<Series>, Problem> {
    let url = model::metrics_url(cloud, cluster, aggregation, window, Utc::now());
    let body = get(transport, cloud, &url, token).await?;
    Ok(model::parse_metrics(&body, aggregation))
}

pub async fn advice<T: HttpTransport>(
    transport: &T,
    cloud: Cloud,
    cluster: &ClusterResource,
    token: &str,
) -> Result<AdviceList, Problem> {
    let mut items = Vec::new();
    let url = model::advice_url(cloud, cluster);
    let partial = pages(transport, cloud, url, token, |body| {
        items.extend(model::parse_advice(body, cluster));
        true
    })
    .await?;
    Ok(AdviceList { items, partial })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use sqlly_services::security::token_flow::{HttpResponse, TokenFlowError};

    use super::*;

    const SUB_A: &str = "a5481ee1-95df-47d0-85d4-dd3f0dfa19bc";
    const SUB_B: &str = "b5481ee1-95df-47d0-85d4-dd3f0dfa19bc";
    const SERVER: &str = "https://adx1.westeurope.kusto.windows.net";

    /// Answers by a piece of the address, and keeps what it was asked.
    struct Fake {
        replies: Vec<(&'static str, u16, String)>,
        asked: Mutex<Vec<String>>,
    }

    impl Fake {
        fn new(replies: Vec<(&'static str, u16, String)>) -> Self {
            Self {
                replies,
                asked: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl HttpTransport for Fake {
        async fn post_form(
            &self,
            _: &str,
            _: &[(&str, &str)],
        ) -> Result<HttpResponse, TokenFlowError> {
            unreachable!("nothing here signs in")
        }

        async fn get_with_bearer(
            &self,
            url: &str,
            _: &str,
        ) -> Result<HttpResponse, TokenFlowError> {
            self.asked.lock().unwrap().push(url.to_string());
            let reply = self.replies.iter().find(|(part, _, _)| url.contains(part));
            Ok(match reply {
                Some((_, status, body)) => HttpResponse::new(*status, body.clone()),
                None => HttpResponse::new(404, ""),
            })
        }
    }

    fn subscriptions(next: &str) -> String {
        serde_json::json!({
            "value": [{"subscriptionId": SUB_A}, {"subscriptionId": SUB_B}],
            "nextLink": next,
        })
        .to_string()
    }

    fn cluster_list() -> String {
        serde_json::json!({"value": [{
            "id": format!("/subscriptions/{SUB_B}/resourceGroups/rg/providers/Microsoft.Kusto/clusters/adx1"),
            "properties": {"uri": SERVER},
        }]})
        .to_string()
    }

    const DENIED: &str = r#"{"error":{"code":"AuthorizationFailed","message":"no rights"}}"#;

    #[tokio::test]
    async fn a_denied_subscription_does_not_hide_the_cluster() {
        let azure = Fake::new(vec![
            ("/subscriptions?", 200, subscriptions("")),
            (SUB_A, 403, DENIED.into()),
            (SUB_B, 200, cluster_list()),
        ]);
        let found = locate(&azure, Cloud::Public, SERVER, "t").await.unwrap();
        assert_eq!(
            (found.subscription.as_str(), found.name.as_str()),
            (SUB_B, "adx1")
        );

        let azure = Fake::new(vec![
            ("/subscriptions?", 200, subscriptions("")),
            (SUB_A, 403, DENIED.into()),
            (SUB_B, 200, r#"{"value":[]}"#.into()),
        ]);
        assert_eq!(
            locate(&azure, Cloud::Public, SERVER, "t").await,
            Err(Problem::NotFound {
                searched: 2,
                unread: 1
            })
        );
    }

    #[tokio::test]
    async fn offline_mode_stops_a_listing_before_the_sign_in() {
        let _offline = sqlly_ai::outbound::OfflineHere::start();
        let profile = ConnectionProfile::azure_sql_entra_browser("adx", "adx.test", "logs");
        let transport = ReqwestHttpTransport::without_redirects().unwrap();
        let stopped = Problem::Failed(sqlly_ai::outbound::NotSent::Offline.to_string());
        let tokens = [
            token(&profile, transport.clone()).await,
            management_token(&profile, Cloud::Public, transport).await,
        ];
        for token in tokens {
            assert_eq!(
                format!("{token:?}"),
                format!("{:?}", Err::<String, _>(&stopped))
            );
        }
    }

    #[tokio::test]
    async fn the_token_is_never_sent_to_a_host_named_by_a_reply() {
        let azure = Fake::new(vec![(
            "/subscriptions?",
            200,
            subscriptions("https://management.azure.com.evil.example/next"),
        )]);
        let _ = locate(&azure, Cloud::Public, SERVER, "t").await;
        let asked = azure.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 3);
        assert!(asked.iter().all(|url| Cloud::Public.is_management_url(url)));
        let refused = get(&azure, Cloud::China, "https://management.azure.com/x", "t").await;
        assert!(refused.is_err());
        assert_eq!(azure.asked.lock().unwrap().len(), 3, "nothing was sent");
    }

    const WORKSPACE: &str = "c5481ee1-95df-47d0-85d4-dd3f0dfa19bc";

    fn workspace_list() -> String {
        serde_json::json!({"value": [{
            "id": format!("/subscriptions/{SUB_B}/resourcegroups/rg/providers/microsoft.operationalinsights/workspaces/logs"),
            "properties": {"customerId": WORKSPACE},
        }]})
        .to_string()
    }

    fn tables(next: &str) -> String {
        serde_json::json!({
            "value": [{"name": "ContainerLogV2", "properties": {"plan": "Basic"}}],
            "nextLink": next,
        })
        .to_string()
    }

    #[tokio::test]
    async fn table_plans_are_read_from_the_workspaces_own_cloud() {
        let azure = Fake::new(vec![
            ("/subscriptions?", 200, subscriptions("")),
            ("/workspaces/logs/tables?", 200, tables("")),
            (SUB_A, 403, DENIED.into()),
            (SUB_B, 200, workspace_list()),
        ]);
        let name = WorkspaceName::Id(WORKSPACE.to_uppercase());
        let plans = table_plans(&azure, Cloud::UsGovernment, &name, "t")
            .await
            .unwrap();
        assert_eq!(plans.len(), 1);
        assert!(plans[0].plan.as_ref().unwrap().bills_queries());
        let asked = azure.asked.lock().unwrap();
        assert_eq!(asked.len(), 4);
        assert!(
            asked
                .iter()
                .all(|url| url.starts_with("https://management.usgovcloudapi.net/")),
            "{asked:?}"
        );
    }

    #[tokio::test]
    async fn plans_that_were_not_read_are_an_error_and_not_an_empty_list() {
        let endless = tables("https://management.azure.com/subscriptions/x/tables?page=2");
        let resource = sqlly_core::kusto_monitor::ArmScope::parse(&format!(
            "/subscriptions/{SUB_B}/resourceGroups/rg/providers/Microsoft.OperationalInsights/workspaces/logs"
        ))
        .unwrap();
        let name = WorkspaceName::Resource(resource);
        for (status, body) in [
            (403, DENIED.to_string()),
            (200, r#"{"unexpected":1}"#.to_string()),
            (200, endless),
        ] {
            let azure = Fake::new(vec![("/tables?", status, body)]);
            let read = table_plans(&azure, Cloud::Public, &name, "t").await;
            assert!(read.is_err(), "{read:?}");
        }
        let elsewhere = Fake::new(vec![("/subscriptions?", 200, r#"{"value":[]}"#.into())]);
        let name = WorkspaceName::Id(WORKSPACE.into());
        assert!(
            table_plans(&elsewhere, Cloud::Public, &name, "t")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn no_rights_is_told_apart_from_a_failure() {
        for (status, body, problem) in [
            (403, DENIED, Problem::Denied("no rights".into())),
            (401, "", Problem::SignInAgain),
            (302, "", Problem::Failed("HTTP 302".into())),
            (500, "<html>", Problem::Failed("HTTP 500".into())),
        ] {
            let azure = Fake::new(vec![("/subscriptions?", status, body.into())]);
            assert_eq!(
                locate(&azure, Cloud::Public, SERVER, "t").await,
                Err(problem)
            );
        }
    }
}
