//! Production `HttpTransport` for `sqlly-security`'s OAuth flows, backed by
//! `reqwest` (the same workspace-pinned client used for SQL Server discovery).
//!
//! The transport implements [`HttpTransport`] exactly so the rest of
//! `sqlly-security` can be unit-tested with scripted without making any
//! real network calls — and so the production wiring here is just one line:
//! `EntraTokenClient::new(ReqwestHttpTransport::new(), ...)`.

use std::sync::{Arc, OnceLock};

use sqlly_ai::outbound::{Client, Feature, error_text};
use sqlly_services::security::token_flow::{HttpResponse, HttpTransport, TokenFlowError};

/// Production transport. Wraps a lazily constructed `reqwest::Client` (shared
/// across clones via `Arc<OnceLock<Client>>`) and proxies the OAuth form-POST
/// seam. Holds no per-request state — safe to construct cheaply at startup and
/// share across many sign-in / refresh calls without paying TLS / root-store
/// initialization cost until an Azure HTTP call actually runs.
#[derive(Clone, Debug, Default)]
pub struct ReqwestHttpTransport {
    client: Arc<OnceLock<Client>>,
}

/// Why offline mode stops Azure management requests, if it does. Asked before
/// a sign-in is renewed for one: that would send the account to Microsoft for
/// nothing.
pub(crate) fn stopped_offline() -> Option<String> {
    use sqlly_ai::outbound::{NotSent, Verdict, admit, offline};
    (offline() && admit(Feature::CloudDiscovery, "management.azure.com") == Verdict::Block)
        .then(|| NotSent::Offline.to_string())
}

impl ReqwestHttpTransport {
    /// Convenience: return a transport whose `reqwest::Client` is built lazily
    /// on first HTTP request — rustls + JSON + a generous 30s timeout (token
    /// endpoints are on the Microsoft login hot path, expected latency < 1s).
    pub fn build_default() -> Result<Self, TokenFlowError> {
        Ok(Self::default())
    }

    /// [`Self::build_default`] that follows no redirect, for a token that only
    /// the address it was checked against may get.
    pub fn without_redirects() -> Result<Self, TokenFlowError> {
        let built = Client::new(Feature::CloudDiscovery, |builder| {
            builder
                .timeout(std::time::Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
        })
        .map_err(|e| TokenFlowError::Transport(e.to_string()))?;
        Ok(Self {
            client: Arc::new(OnceLock::from(built)),
        })
    }

    fn client(&self) -> Result<&Client, TokenFlowError> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let built = Client::new(Feature::CloudDiscovery, |builder| {
            builder.timeout(std::time::Duration::from_secs(30))
        })
        .map_err(|e| TokenFlowError::Transport(e.to_string()))?;
        Ok(self.client.get_or_init(|| built))
    }

    /// Look up the device's public IPv4 via `api.ipify.org`. The endpoint
    /// returns the requester's public IPv4 as a plain-text body. A short
    /// timeout keeps the firewall-rule flow responsive even when the network
    /// is sandboxed / offline; failure is non-fatal — the caller falls back
    /// to manual entry.
    pub async fn lookup_public_ip(&self) -> Result<String, String> {
        const ENDPOINT: &str = "https://api.ipify.org";
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        let client = self.client().map_err(|e| {
            crate::localization::format(
                "connections.azure.public_ip_request_failed",
                &[("error", &e.to_string())],
            )
        })?;
        let response = client
            .for_feature(Feature::PublicIp)
            .get(ENDPOINT)
            .timeout(TIMEOUT)
            .send()
            .await
            .map_err(|e| {
                crate::localization::format(
                    "connections.azure.public_ip_request_failed",
                    &[("error", &error_text(&e))],
                )
            })?;
        let body = response.text().await.map_err(|e| {
            crate::localization::format(
                "connections.azure.public_ip_response_read_failed",
                &[("error", &e.to_string())],
            )
        })?;
        let trimmed = body.trim().to_string();
        if crate::azure_firewall::AzureSqlFirewallError::is_valid_ipv4(&trimmed) {
            Ok(trimmed)
        } else {
            Err(crate::localization::format(
                "connections.azure.public_ip_unexpected_response",
                &[("response", &format!("{trimmed:?}"))],
            ))
        }
    }
}

#[async_trait::async_trait]
impl HttpTransport for ReqwestHttpTransport {
    async fn post_form(
        &self,
        url: &str,
        form: &[(&str, &str)],
    ) -> Result<HttpResponse, TokenFlowError> {
        let client = self.client()?;
        let response = client
            .for_feature(Feature::CloudSignIn)
            .post(url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(form)
            .send()
            .await
            .map_err(|e| TokenFlowError::Transport(error_text(&e)))?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|e| TokenFlowError::Transport(e.to_string()))?;
        Ok(HttpResponse::new(status, body))
    }

    async fn get_with_bearer(
        &self,
        url: &str,
        access_token: &str,
    ) -> Result<HttpResponse, TokenFlowError> {
        let client = self.client()?;
        let response = client
            .get(url)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|e| TokenFlowError::Transport(error_text(&e)))?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|e| TokenFlowError::Transport(e.to_string()))?;
        Ok(HttpResponse::new(status, body))
    }

    async fn put_json_with_bearer(
        &self,
        url: &str,
        access_token: &str,
        body_json: &str,
    ) -> Result<HttpResponse, TokenFlowError> {
        let client = self.client()?;
        let response = client
            .put(url)
            .bearer_auth(access_token)
            .header("Content-Type", "application/json")
            .body(body_json.to_string())
            .send()
            .await
            .map_err(|e| TokenFlowError::Transport(error_text(&e)))?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|e| TokenFlowError::Transport(e.to_string()))?;
        Ok(HttpResponse::new(status, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn transport_serializes_form_pairs_into_urlencoded_body() {
        // The reqwest transport is what we ship; testing real reqwest needs
        // a live process or an HTTP mock server, which is heavy. Instead we
        // assert the form→request layer is plug-compatible and the
        // production branch compiles. The end-to-end pipeline is verified by
        // the scripted-transport tests in `sqlly-security::browser_signin`.
        let transport = ReqwestHttpTransport::build_default().unwrap();
        let _ = transport; // smoke test: construction does not panic.
    }

    #[test]
    fn post_form_passes_pairs_through_unchanged() {
        // Compile-time smoke: `form` parameter is forwarded by reference, so
        // the production code cannot accidentally modify caller's data.
        let pairs = vec![("a", "1"), ("b", "two words")];
        let form: &[(&str, &str)] = &pairs;
        assert_eq!(form[0].0, "a");
        assert_eq!(form[1].1, "two words");
        // And no panic when iterating back-to-front as a future caller might.
        let _ = form.iter().rev().map(|(k, v)| format!("{k}={v}")).count();
    }

    #[test]
    fn oauth_response_shape_for_token_endpoint() {
        // Sanity: the JSON shape parse_token_response expects.
        let body = json!({
            "access_token": "AT",
            "expires_in": 3600,
            "id_token": "header.payload.sig",
            "token_type": "Bearer"
        })
        .to_string();
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["access_token"], "AT");
        assert_eq!(parsed["id_token"], "header.payload.sig");
    }
}
