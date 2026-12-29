//! The way a connection is really reached.
//!
//! A connection that uses a saved tunnel holds only the tunnel's id
//! (`ConnectionProfile::tunnel_profile`). Whoever opens it has to look the
//! tunnel up, and a caller that forgets must get an error: without its tunnel
//! `localhost:1433` is another server. So the lookup sits here, below
//! everything that connects, and the program that owns the saved tunnels
//! installs a resolver when it starts.

use std::hash::BuildHasher;
use std::sync::{Arc, OnceLock, RwLock};

use crate::connection::{
    ConnectionProfile, ConnectionRoute, SecretProvider, SecretRef, SshAuth, TransportChain,
    TunnelProfile, TunnelProfileId,
};
use crate::{DisplayMessage, StudioError, StudioResult};

/// Finds a saved tunnel. `Ok(None)` when there is none with that id.
pub type TunnelResolver =
    Arc<dyn Fn(TunnelProfileId) -> StudioResult<Option<TunnelProfile>> + Send + Sync>;

static RESOLVER: RwLock<Option<TunnelResolver>> = RwLock::new(None);

/// Sets where saved tunnels come from, for the whole process.
pub fn install_tunnel_resolver(resolver: TunnelResolver) {
    *RESOLVER.write().unwrap_or_else(|e| e.into_inner()) = Some(resolver);
}

/// The error for a saved tunnel that cannot be looked up here.
pub fn unreadable_tunnel() -> StudioError {
    StudioError::ConnectionMessage(DisplayMessage::new(
        "services.connection.saved_tunnel.unreadable",
        "The saved tunnel of this connection could not be read, so SQLLY did not connect.",
    ))
}

/// The saved tunnel `profile` uses, if it uses one.
pub fn saved_tunnel(profile: &ConnectionProfile) -> StudioResult<Option<TunnelProfile>> {
    // Cloned, so that the lock is not held while the resolver runs.
    let resolver = RESOLVER.read().unwrap_or_else(|e| e.into_inner()).clone();
    saved_tunnel_with(profile, resolver.as_ref())
}

fn saved_tunnel_with(
    profile: &ConnectionProfile,
    resolver: Option<&TunnelResolver>,
) -> StudioResult<Option<TunnelProfile>> {
    let Some(id) = profile.tunnel_profile else {
        return Ok(None);
    };
    let resolver = resolver.ok_or_else(unreadable_tunnel)?;
    match resolver(id)? {
        Some(tunnel) if !tunnel.chain.is_empty() => Ok(Some(tunnel)),
        _ => Err(StudioError::ConnectionMessage(DisplayMessage::new(
            "services.connection.saved_tunnel.missing",
            "The saved tunnel of this connection no longer exists or is empty. Choose another tunnel in the connection's settings.",
        ))),
    }
}

/// The hops to `profile`'s server, empty for a direct connection. A saved
/// tunnel wins over hops on the profile itself: those are a copy of it that
/// may be older than the last edit.
pub fn transport_for(profile: &ConnectionProfile) -> StudioResult<TransportChain> {
    Ok(match saved_tunnel(profile)? {
        Some(tunnel) => tunnel.chain,
        None => profile.inline_transport(),
    })
}

/// Refuses a connection that goes through a relay. The relay session belongs
/// to the app's remote services; opened in this process, the address or file
/// name would be this machine's and not the one behind the relay.
pub fn refuse_relay(profile: &ConnectionProfile) -> StudioResult<()> {
    match profile.route {
        ConnectionRoute::Direct => Ok(()),
        ConnectionRoute::ViaRelay { .. } => {
            Err(StudioError::ConnectionMessage(DisplayMessage::new(
                "services.connection.relay_needs_app",
                "This connection goes through a relay, which this tool cannot use. Choose a connection that is direct or uses a tunnel.",
            )))
        }
    }
}

/// The hops without their passwords: a copy whose passwords were already
/// loaded is still the same way.
pub fn hops_text(chain: &TransportChain) -> String {
    let blank = |auth: &mut SshAuth| match auth {
        SshAuth::Password { secret_ref } => *secret_ref = no_secret(),
        SshAuth::KeyFile { passphrase, .. } => *passphrase = None,
        SshAuth::Agent => {}
    };
    let mut chain = chain.clone();
    if let Some(proxy) = &mut chain.proxy {
        proxy.password = None;
    }
    if let Some(ssh) = &mut chain.ssh {
        blank(&mut ssh.target.auth);
        if let Some(jump) = &mut ssh.jump {
            blank(&mut jump.auth);
        }
    }
    serde_json::to_string(&chain).unwrap_or_default()
}

fn no_secret() -> SecretRef {
    SecretRef {
        provider: SecretProvider::InMemory,
        key: String::new(),
    }
}

/// A number for `text` that is only good within this process: host names and
/// logins must not be guessable from a key that reaches a log.
fn fingerprint(text: &str) -> u64 {
    static KEYS: OnceLock<std::collections::hash_map::RandomState> = OnceLock::new();
    KEYS.get_or_init(Default::default).hash_one(text)
}

/// Tells one set of hops from another, for keys kept in memory. Never for the
/// disk: see [`fingerprint`].
pub fn hops_key(chain: &TransportChain) -> u64 {
    fingerprint(&hops_text(chain))
}

/// Tells apart two ways to the same address, for keys kept in memory. `None`
/// for a direct connection. Never for the disk: see [`fingerprint`].
pub fn way_to_server(profile: &ConnectionProfile) -> Option<String> {
    let relay = match &profile.route {
        ConnectionRoute::Direct => String::new(),
        // The rest of a route is advice on where to look first.
        ConnectionRoute::ViaRelay {
            relay_device_id,
            pair_id,
            ..
        } => format!("{relay_device_id}/{pair_id}"),
    };
    let hops = match transport_for(profile) {
        Ok(chain) if chain.is_empty() => String::new(),
        Ok(chain) => hops_text(&chain),
        // Opening it fails too; until then it shares nothing.
        Err(_) => format!("unresolved:{:?}", profile.tunnel_profile),
    };
    if relay.is_empty() && hops.is_empty() {
        return None;
    }
    let text = serde_json::to_string(&(relay, hops)).unwrap_or_default();
    Some(format!("{:016x}", fingerprint(&text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::{ProxyHop, ProxyKind};

    fn chain(host: &str) -> TransportChain {
        TransportChain {
            proxy: Some(ProxyHop {
                kind: ProxyKind::Socks5,
                host: host.to_string(),
                port: 1080,
                username: None,
                password: None,
            }),
            ..TransportChain::default()
        }
    }

    fn profile() -> ConnectionProfile {
        ConnectionProfile::sql_login(
            "t",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "pw".to_string(),
            },
        )
    }

    fn resolver(id: TunnelProfileId, chain: TransportChain) -> TunnelResolver {
        Arc::new(move |asked| {
            Ok((asked == id).then(|| TunnelProfile {
                id,
                name: "bastion".to_string(),
                chain: chain.clone(),
            }))
        })
    }

    #[test]
    fn a_connection_without_a_saved_tunnel_needs_no_resolver() {
        assert!(saved_tunnel_with(&profile(), None).is_ok_and(|tunnel| tunnel.is_none()));
    }

    #[test]
    fn a_saved_tunnel_nobody_can_look_up_is_an_error() {
        let id = uuid::Uuid::new_v4();
        let mut profile = profile();
        profile.tunnel_profile = Some(id);
        // A copy of the tunnel on the profile does not help.
        profile.transport = chain("old.example.com");

        assert!(saved_tunnel_with(&profile, None).is_err());
        let other = resolver(uuid::Uuid::new_v4(), chain("a.example.com"));
        assert!(saved_tunnel_with(&profile, Some(&other)).is_err());
        let empty = resolver(id, TransportChain::default());
        assert!(saved_tunnel_with(&profile, Some(&empty)).is_err());
    }

    /// The only test in this process that installs a resolver.
    #[test]
    fn the_saved_tunnel_wins_and_sessions_follow_it() {
        let id = uuid::Uuid::new_v4();
        let mut raw = profile();
        raw.tunnel_profile = Some(id);
        let mut resolved = raw.clone();
        resolved.transport = chain("old.example.com");

        install_tunnel_resolver(resolver(id, chain("new.example.com")));
        assert_eq!(transport_for(&resolved).unwrap(), chain("new.example.com"));
        let before = raw.session_identity();
        assert_eq!(before, resolved.session_identity(), "one connection");
        assert_ne!(before, profile().session_identity(), "not the direct one");
        assert!(!before.contains("example"), "{before}");

        install_tunnel_resolver(resolver(id, chain("edited.example.com")));
        assert_ne!(before, raw.session_identity(), "the tunnel was edited");
    }

    #[test]
    fn a_direct_connection_keeps_its_plain_identity() {
        assert_eq!(profile().session_identity(), profile().pool_identity());
        assert_eq!(way_to_server(&profile()), None);
    }

    #[test]
    fn a_tunnel_password_is_not_part_of_the_key() {
        let mut stored = chain("a.example.com");
        let mut loaded = stored.clone();
        let secret = |provider, key: &str| {
            Some(SecretRef {
                provider,
                key: key.to_string(),
            })
        };
        stored.proxy.as_mut().unwrap().password = secret(SecretProvider::MacOsKeychain, "id");
        loaded.proxy.as_mut().unwrap().password = secret(SecretProvider::InMemory, "hunter2");
        assert_eq!(hops_key(&stored), hops_key(&loaded));
        assert_ne!(hops_key(&stored), hops_key(&chain("b.example.com")));
    }

    /// Connecting replaces the keychain reference in `ssh_tunnel` by the
    /// password itself.
    #[test]
    fn a_copy_with_loaded_passwords_is_the_same_connection() {
        use crate::connection::{SshHop, SshTunnelConfig};
        let ssh = |provider, key: &str| SshTunnelConfig {
            target: SshHop {
                host: "bastion.example.com".to_string(),
                port: 22,
                username: "deploy".to_string(),
                auth: SshAuth::Password {
                    secret_ref: SecretRef {
                        provider,
                        key: key.to_string(),
                    },
                },
            },
            jump: None,
            keepalive: Default::default(),
        };
        let mut raw = profile();
        raw.ssh_tunnel = Some(ssh(SecretProvider::MacOsKeychain, "id"));
        let mut loaded = raw.clone();
        loaded.ssh_tunnel = Some(ssh(SecretProvider::InMemory, "hunter2"));
        assert_eq!(raw.session_identity(), loaded.session_identity());
        assert_ne!(raw.session_identity(), profile().session_identity());
    }

    #[test]
    fn relay_and_direct_share_no_session() {
        let mut relayed = profile();
        relayed.route = ConnectionRoute::ViaRelay {
            relay_device_id: "d".to_string(),
            pair_id: "p".to_string(),
            relay_hint: None,
        };
        assert_ne!(relayed.session_identity(), profile().session_identity());
        assert!(refuse_relay(&relayed).is_err());
        assert!(refuse_relay(&profile()).is_ok());
    }
}
