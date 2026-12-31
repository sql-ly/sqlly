//! Azure Monitor query packs over Azure Resource Manager. Every address comes
//! from `sqlly_kusto::saved_queries`, which builds only query pack addresses
//! on `management.azure.com`, so the user's token goes nowhere else.

use sqlly_kusto::saved_queries::{
    PackQuery, QueryPack, next_link, packs_url, read_pack_queries, read_packs,
};
use sqlly_services::security::azure::EntraAccountId;
use sqlly_services::security::azure_discovery::{AzureDiscoveryClient, map_arm_error};
use sqlly_services::security::token_flow::{HttpResponse, HttpTransport};

use crate::azure_http::ReqwestHttpTransport;

const MAX_PAGES: usize = 50;

#[derive(Default)]
pub struct Packs {
    pub packs: Vec<QueryPack>,
    pub subscriptions: usize,
    /// Subscriptions whose packs could not be listed, and why the first
    /// one could not.
    pub unread: usize,
    pub problem: Option<String>,
}

#[derive(Default)]
pub struct PackQueries {
    pub queries: Vec<PackQuery>,
    /// Queries Azure sent without a text, or pages past the limit.
    pub unread: usize,
    pub cut: bool,
}

fn transport() -> Result<ReqwestHttpTransport, String> {
    ReqwestHttpTransport::build_default().map_err(|e| e.to_string())
}

fn body(response: HttpResponse) -> Result<String, String> {
    if response.status >= 400 {
        return Err(map_arm_error(response.status, &response.body).to_string());
    }
    Ok(response.body)
}

/// Every page from `url`, and whether the page limit cut the list.
async fn pages(
    transport: &impl HttpTransport,
    url: String,
    token: &str,
) -> Result<(Vec<String>, bool), String> {
    let mut pages = Vec::new();
    let mut next = Some(url);
    while let Some(url) = next.take() {
        if pages.len() == MAX_PAGES {
            return Ok((pages, true));
        }
        let page = body(
            transport
                .get_with_bearer(&url, token)
                .await
                .map_err(|e| e.to_string())?,
        )?;
        next = next_link(&page);
        pages.push(page);
    }
    Ok((pages, false))
}

pub async fn list_packs(account: EntraAccountId, token: String) -> Result<Packs, String> {
    let transport = transport()?;
    let subscriptions = AzureDiscoveryClient::new(transport.clone())
        .list_subscriptions(&account, &token)
        .await
        .map_err(|e| e.to_string())?;
    let mut found = Packs {
        subscriptions: subscriptions.len(),
        ..Packs::default()
    };
    for subscription in &subscriptions {
        let Some(url) = packs_url(&subscription.subscription_id) else {
            found.unread += 1;
            continue;
        };
        let packs = pages(&transport, url, &token)
            .await
            .and_then(|(pages, cut)| {
                let mut packs = Vec::new();
                for page in &pages {
                    packs.extend(read_packs(page).map_err(|e| e.to_string())?);
                }
                Ok((packs, cut))
            });
        match packs {
            Ok((packs, cut)) => {
                found.packs.extend(packs);
                found.unread += usize::from(cut);
            }
            Err(problem) => {
                found.unread += 1;
                found.problem.get_or_insert(problem);
            }
        }
    }
    found.packs.sort_by_key(|pack| pack.name.to_lowercase());
    Ok(found)
}

pub async fn list_queries(pack: QueryPack, token: String) -> Result<PackQueries, String> {
    let url = pack.queries_url().ok_or_else(|| pack.id.clone())?;
    let (pages, cut) = pages(&transport()?, url, &token).await?;
    let mut found = PackQueries {
        cut,
        ..PackQueries::default()
    };
    for page in &pages {
        let (queries, unread) = read_pack_queries(page).map_err(|e| e.to_string())?;
        found.queries.extend(queries);
        found.unread += unread;
    }
    found.queries.sort_by_key(|query| query.name.to_lowercase());
    Ok(found)
}

/// Save one new query. `url` holds an id made for it, so no query already in
/// the pack is replaced.
pub async fn add_query(url: String, body_json: String, token: String) -> Result<(), String> {
    body(
        transport()?
            .put_json_with_bearer(&url, &token, &body_json)
            .await
            .map_err(|e| e.to_string())?,
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::security::token_flow::TokenFlowError;

    /// Always links to another page.
    struct Endless;

    #[async_trait::async_trait]
    impl HttpTransport for Endless {
        async fn post_form(
            &self,
            _: &str,
            _: &[(&str, &str)],
        ) -> Result<HttpResponse, TokenFlowError> {
            Err(TokenFlowError::Transport("unused".to_string()))
        }

        async fn get_with_bearer(&self, _: &str, _: &str) -> Result<HttpResponse, TokenFlowError> {
            Ok(HttpResponse::new(
                200,
                r#"{"value":[],"nextLink":"https://management.azure.com/next"}"#.to_string(),
            ))
        }
    }

    #[tokio::test]
    async fn a_list_that_never_ends_is_cut_and_says_so() {
        let (pages, cut) = pages(&Endless, "https://management.azure.com/a".to_string(), "t")
            .await
            .expect("pages");
        assert_eq!((pages.len(), cut), (MAX_PAGES, true));
    }

    #[test]
    fn a_refusal_is_an_error_not_an_empty_pack() {
        let refused = HttpResponse::new(
            403,
            r#"{"error":{"code":"AuthorizationFailed","message":"no access"}}"#.to_string(),
        );
        assert!(body(refused).unwrap_err().contains("no access"));
    }
}
