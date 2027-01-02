//! HTTPS requests that carry a secret address, and the generic webhook.
//!
//! The address is checked before anything is sent: `https` only, no
//! credentials in it, and no private, loopback or link-local host unless the
//! user allowed that for this channel. Every address the name resolves to is
//! checked at connect time. Redirects are never followed, because the next
//! host would receive the message.

use std::error::Error as StdError;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};
use sqlly_ai::outbound::{Client, Feature, error_text, is_blocked};

use super::{DeliveryError, Failed, Message, secret};
use crate::media_lab::is_forbidden_address;

const PRIVATE: &str =
    "the host is a private or local address; allow it for this channel if that is what you want";

/// Bytes of attachments a generic webhook gets inline.
const MAX_INLINE: usize = 5 * 1024 * 1024;

#[derive(Debug)]
struct PrivateAddress;

impl std::fmt::Display for PrivateAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(PRIVATE)
    }
}

impl StdError for PrivateAddress {}

struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let found: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if found.iter().any(|a| is_forbidden_address(a.ip())) {
                return Err(Box::new(PrivateAddress) as Box<dyn StdError + Send + Sync>);
            }
            let addresses: reqwest::dns::Addrs = Box::new(found.into_iter());
            Ok(addresses)
        })
    }
}

/// The checks that need no network. The error never repeats the address.
pub fn check_url(url: &str, allow_private: bool) -> Result<reqwest::Url, DeliveryError> {
    let refuse = |reason: &str| Err(DeliveryError::NotSent(reason.to_string()));
    let Ok(url) = reqwest::Url::parse(url) else {
        return refuse("the webhook address is not a valid URL");
    };
    if url.scheme() != "https" {
        return refuse("the webhook address must start with https://");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return refuse("the webhook address must not contain user:password@");
    }
    let Some(host) = url.host_str().filter(|host| !host.is_empty()) else {
        return refuse("the webhook address has no host");
    };
    // The resolver is not asked about a host that is already an address.
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    if !allow_private && literal.parse::<IpAddr>().is_ok_and(is_forbidden_address) {
        return refuse(PRIVATE);
    }
    Ok(url)
}

pub(super) fn client(allow_private: bool) -> Result<Client, DeliveryError> {
    Client::new(Feature::Webhooks, move |builder| {
        let builder = builder
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30));
        if allow_private {
            builder
        } else {
            // Through a proxy the host would be looked up there, unchecked.
            builder.no_proxy().dns_resolver(Arc::new(PublicOnly))
        }
    })
    .map_err(|e| DeliveryError::NotSent(e.without_url().to_string()))
}

/// What a request that got no answer means.
pub(super) fn no_answer(error: reqwest::Error) -> Failed {
    if is_blocked(&error) {
        return DeliveryError::NotSent(error_text(&error)).into();
    }
    let mut source: Option<&(dyn StdError + 'static)> = Some(&error);
    while let Some(current) = source {
        if current.downcast_ref::<PrivateAddress>().is_some() {
            return DeliveryError::NotSent(PRIVATE.to_string()).into();
        }
        source = current.source();
    }
    if error.is_connect() {
        Failed {
            error: DeliveryError::NotSent("could not connect to the service".into()),
            again_after: Some(Duration::from_secs(2)),
        }
    } else {
        DeliveryError::Unknown("the service did not answer in time".into()).into()
    }
}

/// What an answer means. A redirect is a refusal, a 5xx may have been
/// accepted, and a 429 was not.
pub(super) fn judge(status: u16, retry_after: Option<u64>) -> Result<(), Failed> {
    match status {
        200..=299 => Ok(()),
        300..=399 => Err(DeliveryError::Refused(format!(
            "the service answered with a redirect (HTTP {status}); redirects are not followed"
        ))
        .into()),
        429 => Err(Failed {
            error: DeliveryError::NotSent("the service is limiting requests (HTTP 429)".into()),
            again_after: retry_after
                .filter(|seconds| *seconds <= 30)
                .map(|seconds| Duration::from_secs(seconds.max(1))),
        }),
        408 | 500..=599 => {
            Err(DeliveryError::Unknown(format!("the service answered HTTP {status}")).into())
        }
        _ => Err(DeliveryError::Refused(format!("the service answered HTTP {status}")).into()),
    }
}

pub(super) fn retry_after(response: &reqwest::Response) -> Option<u64> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub(super) async fn post(url: &str, payload: &Value, allow_private: bool) -> Result<(), Failed> {
    let url = check_url(url, allow_private)?;
    let response = client(allow_private)?
        .post(url)
        .json(payload)
        .send()
        .await
        .map_err(no_answer)?;
    judge(response.status().as_u16(), retry_after(&response))
}

/// Post `payload` once, without trying again.
pub async fn post_json(
    url: &str,
    payload: &Value,
    allow_private: bool,
) -> Result<(), DeliveryError> {
    post(url, payload, allow_private)
        .await
        .map_err(|failed| failed.error)
}

fn payload(message: &Message) -> Value {
    let total: usize = message.attachments.iter().map(|a| a.bytes.len()).sum();
    let attachments: Vec<Value> = message
        .attachments
        .iter()
        .map(|a| {
            let mut entry = json!({
                "file_name": a.file_name,
                "media_type": a.media_type,
                "bytes": a.bytes.len(),
            });
            if total <= MAX_INLINE {
                entry["content_base64"] =
                    json!(base64::engine::general_purpose::STANDARD.encode(&a.bytes));
            } else {
                entry["omitted"] = json!("the attachments are larger than 5 MB together");
            }
            entry
        })
        .collect();
    json!({
        "source": "sqlly",
        "title": message.title,
        "markdown": message.markdown,
        "link": message.link,
        "attachments": attachments,
    })
}

pub(super) async fn send(saved: &str, message: &Message) -> Result<(), Failed> {
    let endpoint = secret::endpoint(saved)?;
    post(&endpoint.url, &payload(message), endpoint.allow_private).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn offline_nothing_is_posted_and_the_reason_is_plain() {
        let _offline = sqlly_ai::outbound::OfflineHere::start();
        let sent = post_json("https://hooks.example.invalid/x", &json!({}), false).await;
        let said = sqlly_ai::outbound::NotSent::Offline.to_string();
        assert_eq!(sent, Err(DeliveryError::NotSent(said)));
    }

    #[test]
    fn private_hosts_need_permission_and_https_always_holds() {
        for private in [
            "https://127.0.0.1/x",
            "https://10.1.2.3/x",
            "https://169.254.169.254/latest",
            "https://[::1]/x",
            "https://[::ffff:192.168.0.1]/x",
            "https://2130706433/x",
        ] {
            assert!(check_url(private, false).is_err(), "{private}");
            assert!(check_url(private, true).is_ok(), "{private}");
        }
        for never in [
            "http://hooks.example.com/x",
            "https://user:pw@hooks.example.com/x",
            "file:///etc/passwd",
            "nonsense",
        ] {
            assert!(check_url(never, true).is_err(), "{never}");
        }
        assert!(check_url("https://hooks.example.com/x", false).is_ok());
    }

    #[test]
    fn only_an_answer_that_accepted_nothing_is_tried_again() {
        assert!(judge(204, None).is_ok());
        let again = |status, after| judge(status, after).unwrap_err().again_after;
        assert_eq!(again(429, Some(5)), Some(Duration::from_secs(5)));
        for (status, after) in [(429, None), (429, Some(3600)), (302, None), (404, None)] {
            assert_eq!(again(status, after), None, "{status}");
        }
        for status in [408, 500, 502, 504] {
            let failed = judge(status, Some(1)).unwrap_err();
            assert!(matches!(failed.error, DeliveryError::Unknown(_)));
            assert_eq!(failed.again_after, None, "{status} may have been accepted");
        }
        assert!(matches!(
            judge(307, None).unwrap_err().error,
            DeliveryError::Refused(_)
        ));
    }

    #[test]
    fn large_attachments_are_named_not_dropped_silently() {
        let mut message = Message {
            title: "Orders".into(),
            attachments: vec![super::super::Attachment {
                file_name: "chart.png".into(),
                media_type: "image/png".into(),
                bytes: vec![1, 2, 3],
            }],
            ..Message::default()
        };
        assert_eq!(
            payload(&message)["attachments"][0]["content_base64"],
            "AQID"
        );
        message.attachments[0].bytes = vec![0; MAX_INLINE + 1];
        let big = payload(&message);
        assert!(big["attachments"][0].get("content_base64").is_none());
        assert!(big["attachments"][0]["omitted"].is_string());
    }
}
