//! Reads the public Azure price list. No sign-in, no cookies, and nothing in
//! the request beyond what [`price_urls`] puts there: region, currency and
//! product names.

use std::sync::OnceLock;
use std::time::Duration;

use sqlly_kusto::cost::{PriceBook, PricePage, PriceScope, parse_page, price_urls};

use sqlly_ai::outbound::{Client, Feature, error_text, is_blocked};

use crate::localization;

fn client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let built = Client::new(Feature::CloudDiscovery, |builder| {
        builder.timeout(Duration::from_secs(30))
    })
    .map_err(|e| e.to_string())?;
    Ok(CLIENT.get_or_init(|| built))
}

/// The price list refuses the odd request with "too many requests", even a
/// lone one, and answers the same request a few seconds later.
const PAUSES: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

fn worth_repeating(error: &reqwest::Error) -> bool {
    match error.status() {
        Some(status) => {
            status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
        }
        None => !is_blocked(error) && (error.is_connect() || error.is_timeout()),
    }
}

async fn text_of(client: &Client, url: &str) -> Result<String, reqwest::Error> {
    let answer = client.get(url).send().await?.error_for_status()?;
    answer.text().await
}

async fn body(client: &Client, url: &str, pauses: &[Duration]) -> Result<String, reqwest::Error> {
    for pause in pauses {
        match text_of(client, url).await {
            Err(error) if worth_repeating(&error) => tokio::time::sleep(*pause).await,
            outcome => return outcome,
        }
    }
    text_of(client, url).await
}

async fn page(url: String, scope: &PriceScope) -> Result<PricePage, String> {
    let body = body(client()?, &url, &PAUSES).await.map_err(|e| {
        if is_blocked(&e) {
            error_text(&e)
        } else {
            e.without_url().to_string()
        }
    })?;
    parse_page(&body, scope).map_err(|e| e.to_string())
}

/// Every price for `scope`. A part that fails leaves the book marked
/// partial; when nothing could be read the reason comes back instead.
pub(super) async fn prices(scope: PriceScope) -> Result<PriceBook, String> {
    let answers =
        futures::future::join_all(price_urls(&scope).into_iter().map(|url| page(url, &scope)))
            .await;
    let mut pages = Vec::new();
    let mut failure = None;
    for answer in answers {
        match answer {
            Ok(page) => pages.push(page),
            Err(error) => failure = Some(error),
        }
    }
    if let (true, Some(error)) = (pages.is_empty(), &failure) {
        return Err(error.clone());
    }
    let book = PriceBook::new(scope, pages, failure.is_some(), chrono::Utc::now());
    if book.is_empty() {
        return Err(localization::text("kusto_studio.cost.prices.none_listed"));
    }
    Ok(book)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that gives one of `answers` to each request, in order.
    async fn server(answers: &'static [&'static str]) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for answer in answers {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut head = [0u8; 2048];
                let _ = socket.read(&mut head).await;
                let head = format!(
                    "HTTP/1.1 {answer}\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
                );
                let _ = socket.write_all(head.as_bytes()).await;
            }
        });
        format!("http://{address}/")
    }

    #[test]
    fn a_refused_price_request_is_sent_again() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // Not a feature that offline mode stops, whatever this computer has set.
            let client = Client::new(Feature::DatabaseConnection, |b| b.no_proxy()).unwrap();
            let pauses = [Duration::from_millis(1); 2];

            let url = server(&["429 Too Many Requests", "503 Busy", "200 OK"]).await;
            assert_eq!(body(&client, &url, &pauses).await.unwrap(), "{}");

            let url = server(&["429 Too Many Requests"; 3]).await;
            let error = body(&client, &url, &pauses).await.unwrap_err();
            assert_eq!(error.status().map(|s| s.as_u16()), Some(429));

            // A request the price list finds wrong stays wrong.
            let url = server(&["400 Bad Request", "200 OK"]).await;
            let error = body(&client, &url, &pauses).await.unwrap_err();
            assert_eq!(error.status().map(|s| s.as_u16()), Some(400));
        });
    }
}
