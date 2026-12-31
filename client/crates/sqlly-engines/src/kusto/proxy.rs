//! The HTTP proxy a Kusto connection names, shared by the driver and the
//! token requests so both take the same way out.
//!
//! Requests to a cluster go through the proxy as a `CONNECT` tunnel: TLS runs
//! between SQLLY and the cluster, so the proxy never sees a token.

use sha2::{Digest, Sha256};
use sqlly_core::connection::ProxyKind;
use sqlly_core::{ConnectionProfile, DisplayMessage, StudioError, StudioResult};

/// A profile's proxy with its password resolved: deliberately without `Debug`.
pub struct ClusterProxy {
    url: String,
    credentials: Option<(String, String)>,
}

/// Refuses a profile with a tunnel. The driver talks to the cluster's own
/// address, so it would leave the tunnel out without a word. A saved tunnel
/// can also be just a proxy, which is fine.
pub fn refuse_tunnel(profile: &ConnectionProfile) -> StudioResult<()> {
    let hops = crate::ssh::hops_for(profile)?;
    if hops.ssh.is_some() || hops.kube.is_some() || hops.ssm.is_some() {
        return Err(StudioError::InvalidProfileMessage(DisplayMessage::new(
            "services.errors.kusto_tunnel",
            "Azure Data Explorer can't be reached through a tunnel, and this connection has one. SQLLY did not connect. Create the connection again without a tunnel.",
        )));
    }
    Ok(())
}

impl ClusterProxy {
    /// The proxy `profile` names, or `None` to use the system's settings.
    /// Blocking: the password may come from the OS keyring.
    pub fn of(profile: &ConnectionProfile) -> StudioResult<Option<ClusterProxy>> {
        let Some(hop) = crate::ssh::hops_for(profile)?.proxy else {
            return Ok(None);
        };
        if hop.kind != ProxyKind::HttpConnect {
            return Err(StudioError::InvalidProfileMessage(DisplayMessage::new(
                "services.errors.kusto_proxy_kind",
                "Azure Data Explorer connections go through HTTP proxies only; a SOCKS proxy is not supported",
            )));
        }
        let host = hop.host.trim();
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        let user = hop.username.as_deref().map(str::trim).unwrap_or_default();
        let credentials = if user.is_empty() {
            None
        } else {
            let password = match &hop.password {
                Some(secret) if !secret.is_empty_in_memory() => secret.resolve()?,
                _ => String::new(),
            };
            Some((user.to_string(), password))
        };
        Ok(Some(ClusterProxy {
            url: format!("http://{host}:{}", hop.port),
            credentials,
        }))
    }

    /// Tells two proxies apart without holding the password.
    pub fn fingerprint(&self) -> String {
        let (user, password) = self
            .credentials
            .as_ref()
            .map_or(("", ""), |(user, password)| (user, password));
        let mut hash = Sha256::new();
        for part in [self.url.as_str(), user, password] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
        hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Send everything `builder`'s client does through this proxy.
    pub fn apply(&self, builder: reqwest::ClientBuilder) -> StudioResult<reqwest::ClientBuilder> {
        let mut proxy = reqwest::Proxy::all(&self.url).map_err(|error| {
            StudioError::InvalidProfile(format!("the proxy address is not usable: {error}"))
        })?;
        if let Some((user, password)) = &self.credentials {
            proxy = proxy.basic_auth(user, password);
        }
        Ok(builder.proxy(proxy))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::connection::ProxyHop;
    use sqlly_core::{SecretProvider, SecretRef};

    fn profile(kind: ProxyKind, password: &str) -> ConnectionProfile {
        let mut profile = super::super::profile_for("k", "https://c.kusto.windows.net", None, None);
        profile.transport.proxy = Some(ProxyHop {
            kind,
            host: "proxy.example".into(),
            port: 3128,
            username: Some("ann".into()),
            password: Some(SecretRef {
                provider: SecretProvider::InMemory,
                key: password.into(),
            }),
        });
        profile
    }

    #[test]
    fn a_proxy_password_never_shows_in_its_fingerprint_but_changes_it() {
        let print = |password| {
            ClusterProxy::of(&profile(ProxyKind::HttpConnect, password))
                .ok()
                .flatten()
                .expect("a proxy")
                .fingerprint()
        };
        assert_ne!(print("hunter2"), print("hunter3"));
        assert!(!print("hunter2").contains("hunter2"));
    }

    // reqwest without SOCKS support would speak HTTP to the SOCKS port and
    // fail with an unrelated error.
    #[test]
    fn a_socks_proxy_is_refused_with_a_reason() {
        assert!(matches!(
            ClusterProxy::of(&profile(ProxyKind::Socks5, "x")),
            Err(StudioError::InvalidProfileMessage(_))
        ));
    }

    #[tokio::test]
    async fn a_connection_with_a_tunnel_is_refused_and_not_reached_directly() {
        use sqlly_core::connection::{SshAuth, SshHop, SshTunnelConfig};
        let plain = || super::super::profile_for("k", "https://c.kusto.windows.net", None, None);
        let tunnel = SshTunnelConfig {
            target: SshHop {
                host: "bastion".into(),
                port: 22,
                username: "u".into(),
                auth: SshAuth::Agent,
            },
            jump: None,
            keepalive: Default::default(),
        };
        let mut older = plain();
        older.ssh_tunnel = Some(tunnel.clone());
        let mut inline = plain();
        inline.transport.ssh = Some(tunnel);
        let mut saved = plain();
        saved.tunnel_profile = Some(uuid::Uuid::from_u128(1));
        for profile in [older, inline] {
            assert!(matches!(
                super::super::open_client(&profile).await,
                Err(StudioError::InvalidProfileMessage(_))
            ));
        }
        // Nothing in this test can look a saved tunnel up.
        assert!(super::super::open_client(&saved).await.is_err());
        assert!(refuse_tunnel(&plain()).is_ok());
    }

    #[test]
    fn no_proxy_means_the_system_settings() {
        let plain = super::super::profile_for("k", "https://c.kusto.windows.net", None, None);
        assert!(ClusterProxy::of(&plain).ok().flatten().is_none());
    }
}
