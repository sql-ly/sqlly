//! One HTTPS request to a secret manager, with the limits and error wording
//! every provider needs.

use std::path::Path;
use std::time::Duration;

use sqlly_ai::outbound::{Feature, NotSent, Verdict, admit};
use sqlly_core::{DisplayMessage, StudioError, StudioResult};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_DETAIL_CHARS: usize = 300;

pub(super) struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

fn client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        // A redirect would carry the sign-in to another host.
        .redirect(reqwest::redirect::Policy::none())
}

/// Plain HTTP is only for a server on this computer. A proxy from the
/// environment would take the sign-in off it, unencrypted.
fn must_skip_proxy(url: &url::Url) -> bool {
    url.scheme() == "http"
}

/// Ask the offline switch for `target`, a host or a program, and log it.
/// Reading the password of a connection is part of opening it, so the rule of
/// [`Feature::SecretManager`] lets it through, as it does a cloud sign-in.
pub(super) fn permit(provider: &'static str, target: &str) -> StudioResult<()> {
    match admit(Feature::SecretManager, target) {
        Verdict::Block => Err(unreachable(provider, &NotSent::Offline.to_string())),
        Verdict::Send | Verdict::SendLocal => Ok(()),
    }
}

/// Send what `build` makes. `client_cert` is a PEM file with a certificate
/// and its key.
pub(super) async fn send(
    provider: &'static str,
    client_cert: Option<&Path>,
    build: impl FnOnce(&reqwest::Client) -> reqwest::RequestBuilder,
) -> StudioResult<Reply> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let failed = |error: reqwest::Error| unreachable(provider, &chain(&error.without_url()));
    let mut client = self::client();
    if let Some(path) = client_cert {
        let pem = tokio::fs::read(path)
            .await
            .map_err(|error| certificate(path, &error.to_string()))?;
        let identity = reqwest::Identity::from_pem(&pem)
            .map_err(|_| certificate(path, "it needs a PEM certificate and its private key"))?;
        client = client.identity(identity);
    }
    let mut client = client.build().map_err(failed)?;
    let request = build(&client).build().map_err(failed)?;
    permit(provider, request.url().host_str().unwrap_or_default())?;
    if must_skip_proxy(request.url()) {
        client = self::client().no_proxy().build().map_err(failed)?;
    }
    let mut response = client.execute(request).await.map_err(failed)?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_RESPONSE_BYTES {
            return Err(malformed(provider, "a shorter answer"));
        }
    }
    Ok(Reply { status, body })
}

/// The error and its causes: reqwest's own text only says a request failed.
fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

fn certificate(path: &Path, detail: &str) -> StudioError {
    let path = path.display().to_string();
    StudioError::AuthenticationMessage(
        DisplayMessage::new(
            "workbench.vault.errors.certificate",
            format!("The client certificate {path} could not be used: {detail}"),
        )
        .with_arg("path", path)
        .with_arg("detail", detail),
    )
}

pub(super) fn unreachable(provider: &'static str, detail: &str) -> StudioError {
    let detail = shorten(detail);
    StudioError::ConnectionMessage(
        DisplayMessage::new(
            "workbench.vault.errors.unreachable",
            format!("{provider} could not be reached: {detail}"),
        )
        .with_arg("provider", provider)
        .with_arg("detail", detail),
    )
}

/// The provider answered no. `detail` is its own message.
pub(super) fn refused(provider: &'static str, detail: &str) -> StudioError {
    let detail = shorten(detail);
    StudioError::AuthenticationMessage(
        DisplayMessage::new(
            "workbench.vault.errors.refused",
            format!("{provider} did not give the secret: {detail}"),
        )
        .with_arg("provider", provider)
        .with_arg("detail", detail),
    )
}

/// The provider answered without what the reference asks for. The answer
/// itself is never quoted: it may hold the secret.
pub(super) fn malformed(provider: &'static str, wanted: &str) -> StudioError {
    StudioError::AuthenticationMessage(
        DisplayMessage::new(
            "workbench.vault.errors.not_in_answer",
            format!("The answer from {provider} did not have the expected value: {wanted}"),
        )
        .with_arg("provider", provider)
        .with_arg("field", wanted),
    )
}

/// `HTTP 403: permission denied`.
pub(super) fn status_detail(status: u16, message: &str) -> String {
    if message.trim().is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {}", message.trim())
    }
}

/// One line of bounded length, safe to show.
pub(super) fn shorten(text: &str) -> String {
    let line = text
        .split(|c: char| c.is_control())
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    match line.char_indices().nth(MAX_DETAIL_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// `base` with `segments` added, each percent-encoded.
pub(super) fn join<'a>(
    provider: &'static str,
    base: &str,
    segments: impl IntoIterator<Item = &'a str>,
) -> StudioResult<url::Url> {
    let mut url =
        url::Url::parse(base.trim()).map_err(|_| malformed(provider, "a server address"))?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|()| malformed(provider, "a server address"))?;
        path.pop_if_empty();
        for segment in segments {
            // `Url` drops these silently, which would ask for another secret.
            if matches!(segment, "" | "." | "..") {
                return Err(malformed(provider, "a secret name"));
            }
            path.push(segment);
        }
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_climb_or_split_the_path() {
        let join = |segments: &[&str]| {
            join(
                "Vault",
                "https://v.example.com/base/",
                segments.iter().copied(),
            )
        };
        assert_eq!(
            join(&["v1", "a/b?c#d"]).unwrap().as_str(),
            "https://v.example.com/base/v1/a%2Fb%3Fc%23d"
        );
        assert!(join(&["v1", ".."]).is_err());
        assert!(join(&["v1", ""]).is_err());
    }

    #[test]
    fn a_plain_request_to_this_computer_skips_the_proxy() {
        let skips = |url: &str| must_skip_proxy(&url::Url::parse(url).unwrap());
        assert!(skips("http://127.0.0.1:8200/v1/auth/approle/login"));
        assert!(!skips("https://vault.example.com/v1/auth/approle/login"));
    }

    #[test]
    fn vendor_text_becomes_one_bounded_line() {
        assert_eq!(shorten("a\r\n\tb\u{1b}[31m"), "a b [31m");
        assert_eq!(shorten(&"é".repeat(1000)).chars().count(), 301);
    }
}
