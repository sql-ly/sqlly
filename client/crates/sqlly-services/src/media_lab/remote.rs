//! Opt-in remote media fetching.
//!
//! The default policy fetches nothing. When the user enables fetching, a URL
//! must be `https`, carry no credentials, name a host on the user's allowlist,
//! and resolve only to public addresses; the connection is pinned to the
//! checked address so a second DNS answer cannot redirect it, redirects are
//! refused, and the body is capped.

use std::error::Error as StdError;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlly_ai::outbound::{Client, Feature, error_text, is_blocked};
use url::{Host, Url};

pub const DEFAULT_REMOTE_TIMEOUT_SECS: u64 = 15;
pub const MAX_REMOTE_ALLOWLIST: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMediaPolicy {
    /// Off unless the user turns it on for this gallery.
    pub allow_fetch: bool,
    /// Lowercase host names. `*.example.com` matches subdomains of
    /// `example.com`, never `example.com` itself.
    pub allowed_hosts: Vec<String>,
    pub timeout_secs: u64,
}

impl Default for RemoteMediaPolicy {
    fn default() -> Self {
        Self {
            allow_fetch: false,
            allowed_hosts: Vec::new(),
            timeout_secs: DEFAULT_REMOTE_TIMEOUT_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "reason")]
pub enum RemoteBlockReason {
    FetchDisabled,
    Unparseable,
    SchemeNotAllowed { scheme: String },
    CredentialsInUrl,
    HostNotAllowlisted { host: String },
    ForbiddenAddress { address: String },
    ResolutionFailed { detail: String },
    RedirectRefused { status: u16 },
    HttpStatus { status: u16 },
    TooLarge { limit: usize },
    Transport { detail: String },
}

impl std::fmt::Display for RemoteBlockReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FetchDisabled => f.write_str("remote media fetching is off for this gallery"),
            Self::Unparseable => f.write_str("the media URL could not be parsed"),
            Self::SchemeNotAllowed { scheme } => {
                write!(f, "only https URLs may be fetched, not `{scheme}`")
            }
            Self::CredentialsInUrl => f.write_str("URLs containing credentials are never fetched"),
            Self::HostNotAllowlisted { host } => {
                write!(f, "host `{host}` is not on the remote media allowlist")
            }
            Self::ForbiddenAddress { address } => write!(
                f,
                "the host resolves to {address}, a private, loopback, link-local or reserved address"
            ),
            Self::ResolutionFailed { detail } => write!(f, "host lookup failed: {detail}"),
            Self::RedirectRefused { status } => {
                write!(
                    f,
                    "the server answered with redirect {status}; redirects are not followed"
                )
            }
            Self::HttpStatus { status } => write!(f, "the server answered with HTTP {status}"),
            Self::TooLarge { limit } => write!(f, "the media exceeds the {limit}-byte limit"),
            Self::Transport { detail } => write!(f, "remote fetch failed: {detail}"),
        }
    }
}

impl RemoteMediaPolicy {
    pub fn validate(&self) -> Result<(), String> {
        if self.allowed_hosts.len() > MAX_REMOTE_ALLOWLIST {
            return Err(format!(
                "at most {MAX_REMOTE_ALLOWLIST} allowlisted hosts are allowed"
            ));
        }
        for host in &self.allowed_hosts {
            let bare = host.strip_prefix("*.").unwrap_or(host);
            let valid_labels = bare.contains('.')
                && bare.split('.').all(|label| {
                    !label.is_empty()
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
                });
            if !valid_labels {
                return Err(format!(
                    "allowlist entry `{host}` must be a lowercase host name like `cdn.example.com` or `*.example.com`"
                ));
            }
        }
        if self.timeout_secs == 0 || self.timeout_secs > 120 {
            return Err("remote timeout must be in 1..=120 seconds".to_owned());
        }
        Ok(())
    }

    fn host_allowed(&self, host: &str) -> bool {
        self.allowed_hosts
            .iter()
            .any(|entry| match entry.strip_prefix("*.") {
                Some(suffix) => host
                    .strip_suffix(suffix)
                    .is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1),
                None => entry == host,
            })
    }
}

/// A URL that passed every static check; DNS is checked at fetch time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedRemoteUrl {
    pub url: Url,
    pub host: String,
    pub port: u16,
}

/// Static checks that need no network: scheme, credentials, allowlist and IP
/// literals.
pub fn check_remote_media_url(
    raw: &str,
    policy: &RemoteMediaPolicy,
) -> Result<CheckedRemoteUrl, RemoteBlockReason> {
    if !policy.allow_fetch {
        return Err(RemoteBlockReason::FetchDisabled);
    }
    let url = Url::parse(raw.trim()).map_err(|_| RemoteBlockReason::Unparseable)?;
    if url.scheme() != "https" {
        return Err(RemoteBlockReason::SchemeNotAllowed {
            scheme: url.scheme().to_owned(),
        });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(RemoteBlockReason::CredentialsInUrl);
    }
    let host = match url.host() {
        Some(Host::Domain(domain)) => domain.trim_end_matches('.').to_ascii_lowercase(),
        Some(Host::Ipv4(ip)) => {
            return Err(forbidden_or_unlisted(IpAddr::V4(ip)));
        }
        Some(Host::Ipv6(ip)) => {
            return Err(forbidden_or_unlisted(IpAddr::V6(ip)));
        }
        None => return Err(RemoteBlockReason::Unparseable),
    };
    if host == "localhost" || host.ends_with(".localhost") || !policy.host_allowed(&host) {
        return Err(RemoteBlockReason::HostNotAllowlisted { host });
    }
    let port = url.port_or_known_default().unwrap_or(443);
    Ok(CheckedRemoteUrl { url, host, port })
}

/// IP-literal URLs are never fetched: an allowlist names hosts, and a public
/// literal would bypass it.
fn forbidden_or_unlisted(ip: IpAddr) -> RemoteBlockReason {
    if is_forbidden_address(ip) {
        RemoteBlockReason::ForbiddenAddress {
            address: ip.to_string(),
        }
    } else {
        RemoteBlockReason::HostNotAllowlisted {
            host: ip.to_string(),
        }
    }
}

/// Addresses no remote media fetch may reach: loopback, private, link-local,
/// carrier-grade NAT, unique-local, multicast, documentation, benchmarking,
/// unspecified and broadcast ranges, including IPv4 embedded in IPv6.
pub fn is_forbidden_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => forbidden_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return forbidden_v4(v4);
            }
            forbidden_v6(v6)
        }
    }
}

fn forbidden_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240
}

fn forbidden_v6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xffc0) == 0xfec0
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        || (segments[0] == 0x0064 && segments[1] == 0xff9b)
        || segments[..6] == [0, 0, 0, 0, 0, 0]
}

#[derive(Debug)]
struct ForbiddenAddressError(String);

impl std::fmt::Display for ForbiddenAddressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "forbidden address: {}", self.0)
    }
}

impl StdError for ForbiddenAddressError {}

#[derive(Debug)]
struct DnsResolutionError(String);

impl std::fmt::Display for DnsResolutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl StdError for DnsResolutionError {}

/// DNS resolver that validates every returned address against
/// [`is_forbidden_address`] before reqwest opens a socket, preventing DNS
/// rebinding to private/loopback/link-local addresses across a shared client.
struct SsrfValidatingResolver;

impl reqwest::dns::Resolve for SsrfValidatingResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|err| -> Box<dyn StdError + Send + Sync> {
                    Box::new(DnsResolutionError(err.to_string()))
                })?
                .collect();
            if addresses.is_empty() {
                return Err(Box::new(DnsResolutionError("no addresses".to_owned()))
                    as Box<dyn StdError + Send + Sync>);
            }
            if let Some(bad) = addresses.iter().find(|a| is_forbidden_address(a.ip())) {
                return Err(Box::new(ForbiddenAddressError(bad.ip().to_string()))
                    as Box<dyn StdError + Send + Sync>);
            }
            let addrs: reqwest::dns::Addrs = Box::new(addresses.into_iter());
            Ok(addrs)
        })
    }
}

fn classify_reqwest_error(err: reqwest::Error) -> RemoteBlockReason {
    let mut current: Option<&(dyn StdError + 'static)> = Some(&err);
    while let Some(source) = current {
        if let Some(forbidden) = source.downcast_ref::<ForbiddenAddressError>() {
            return RemoteBlockReason::ForbiddenAddress {
                address: forbidden.0.clone(),
            };
        }
        if let Some(dns) = source.downcast_ref::<DnsResolutionError>() {
            return RemoteBlockReason::ResolutionFailed {
                detail: dns.0.clone(),
            };
        }
        current = source.source();
    }
    RemoteBlockReason::Transport {
        detail: if is_blocked(&err) {
            error_text(&err)
        } else {
            err.without_url().to_string()
        },
    }
}

/// Builds a shared `reqwest::Client` configured with HTTPS-only, no redirects,
/// timeout from `policy`, and SSRF-validating DNS resolution.
pub fn build_remote_media_client(policy: &RemoteMediaPolicy) -> Result<Client, RemoteBlockReason> {
    policy
        .validate()
        .map_err(|detail| RemoteBlockReason::Transport { detail })?;
    let timeout = Duration::from_secs(policy.timeout_secs);
    Client::new(Feature::MediaFetch, move |builder| {
        builder
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .dns_resolver(Arc::new(SsrfValidatingResolver))
    })
    .map_err(|err| RemoteBlockReason::Transport {
        detail: err.to_string(),
    })
}

/// Fetches at most `limit` bytes using an already-built SSRF-validating client.
pub async fn fetch_remote_media_with_client(
    client: &Client,
    raw: &str,
    policy: &RemoteMediaPolicy,
    limit: usize,
) -> Result<Vec<u8>, RemoteBlockReason> {
    let checked = check_remote_media_url(raw, policy)?;
    let response = client
        .get(&checked.url)
        .send()
        .await
        .map_err(classify_reqwest_error)?;
    let status = response.status();
    if status.is_redirection() {
        return Err(RemoteBlockReason::RedirectRefused {
            status: status.as_u16(),
        });
    }
    if !status.is_success() {
        return Err(RemoteBlockReason::HttpStatus {
            status: status.as_u16(),
        });
    }
    crate::lance_util::read_response_bounded(response, limit)
        .await
        .map_err(|err| match err {
            crate::lance_util::BoundedReadError::TooLarge { .. } => {
                RemoteBlockReason::TooLarge { limit }
            }
            crate::lance_util::BoundedReadError::Transport(err) => classify_reqwest_error(err),
        })
}

/// Resolves, re-checks every address, and fetches at most `limit` bytes.
pub async fn fetch_remote_media(
    raw: &str,
    policy: &RemoteMediaPolicy,
    limit: usize,
) -> Result<Vec<u8>, RemoteBlockReason> {
    policy
        .validate()
        .map_err(|detail| RemoteBlockReason::Transport { detail })?;
    // Static URL checks run before constructing an HTTP client so disabled
    // policies or malformed URLs return immediately.
    check_remote_media_url(raw, policy)?;
    let client = build_remote_media_client(policy)?;
    fetch_remote_media_with_client(&client, raw, policy, limit).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled(hosts: &[&str]) -> RemoteMediaPolicy {
        RemoteMediaPolicy {
            allow_fetch: true,
            allowed_hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
            ..RemoteMediaPolicy::default()
        }
    }

    #[test]
    fn default_policy_blocks_every_url() {
        assert_eq!(
            check_remote_media_url(
                "https://cdn.example.com/a.png",
                &RemoteMediaPolicy::default()
            ),
            Err(RemoteBlockReason::FetchDisabled)
        );
    }

    #[test]
    fn only_https_without_credentials_on_allowlisted_hosts_passes() {
        let policy = enabled(&["cdn.example.com", "*.images.example.org"]);
        assert!(check_remote_media_url("https://cdn.example.com/a.png", &policy).is_ok());
        assert!(check_remote_media_url("https://a.images.example.org/x.jpg", &policy).is_ok());
        assert!(matches!(
            check_remote_media_url("https://images.example.org/x.jpg", &policy),
            Err(RemoteBlockReason::HostNotAllowlisted { .. })
        ));
        assert!(matches!(
            check_remote_media_url("http://cdn.example.com/a.png", &policy),
            Err(RemoteBlockReason::SchemeNotAllowed { .. })
        ));
        for scheme in [
            "file:///etc/passwd",
            "ftp://cdn.example.com/a",
            "s3://bucket/key",
        ] {
            assert!(matches!(
                check_remote_media_url(scheme, &policy),
                Err(RemoteBlockReason::SchemeNotAllowed { .. })
            ));
        }
        assert_eq!(
            check_remote_media_url("https://user:pw@cdn.example.com/a.png", &policy),
            Err(RemoteBlockReason::CredentialsInUrl)
        );
        assert!(matches!(
            check_remote_media_url("https://evil.com/a.png", &policy),
            Err(RemoteBlockReason::HostNotAllowlisted { .. })
        ));
        assert!(matches!(
            check_remote_media_url("https://cdn.example.com.evil.com/a.png", &policy),
            Err(RemoteBlockReason::HostNotAllowlisted { .. })
        ));
    }

    #[test]
    fn private_loopback_and_link_local_literals_are_blocked_even_if_listed() {
        let policy = enabled(&["cdn.example.com"]);
        for url in [
            "https://127.0.0.1/a.png",
            "https://10.0.0.5/a.png",
            "https://192.168.1.1/a.png",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/a.png",
            "https://[fe80::1]/a.png",
            "https://[fd00::1]/a.png",
            "https://[::ffff:127.0.0.1]/a.png",
            "https://100.64.0.1/a.png",
        ] {
            assert!(
                matches!(
                    check_remote_media_url(url, &policy),
                    Err(RemoteBlockReason::ForbiddenAddress { .. })
                ),
                "{url}"
            );
        }
        assert!(matches!(
            check_remote_media_url("https://localhost/a.png", &enabled(&["localhost.test"])),
            Err(RemoteBlockReason::HostNotAllowlisted { .. })
        ));
        assert!(!is_forbidden_address("1.2.3.4".parse().unwrap()));
    }

    #[test]
    fn allowlist_entries_are_validated() {
        for invalid in [
            "CDN.example.com",
            "*",
            "https://cdn.example.com",
            "..",
            "*..",
            "*.example..com",
            ".example.com",
            "example.com.",
            "-bad.example.com",
            "bad-.example.com",
            "a.*.example.com",
            "bad_label.example.com",
        ] {
            assert!(
                enabled(&[invalid]).validate().is_err(),
                "expected `{invalid}` to be rejected"
            );
        }
        assert!(enabled(&["*.example.com"]).validate().is_ok());
        assert!(enabled(&["cdn-1.example-2.com"]).validate().is_ok());
    }

    /// `localhost` needs no network, and only this resolver refuses it. The
    /// lookup of a name that does not exist can take longer than the timeout.
    #[tokio::test]
    async fn build_remote_media_client_resolves_through_ssrf_resolver_without_proxy() {
        let client = build_remote_media_client(&enabled(&["cdn.example.com"])).unwrap();
        let url = Url::parse("https://localhost:1/a.png").unwrap();
        let err = classify_reqwest_error(client.get(&url).send().await.unwrap_err());
        assert!(
            matches!(err, RemoteBlockReason::ForbiddenAddress { .. }),
            "expected SsrfValidatingResolver to refuse the address, got {err:?}"
        );
    }

    #[tokio::test]
    async fn fetch_refuses_before_touching_the_network_when_disabled() {
        assert_eq!(
            fetch_remote_media(
                "https://cdn.example.com/a.png",
                &RemoteMediaPolicy::default(),
                10
            )
            .await,
            Err(RemoteBlockReason::FetchDisabled)
        );
    }
}
