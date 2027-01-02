//! Which imported connections may read their secret. An imported file chooses
//! both the secret and the server it is sent to, so the person agrees to the
//! pair once, on this computer, before either is contacted.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlly_core::external_secret::ExternalSecret;
use sqlly_core::saved_tunnel::transport_for;
use sqlly_core::{
    ConnectionProfile, ConnectionProvenance, ConnectionRoute, DatabaseType, DisplayMessage,
    StudioError, StudioResult, TransportChain,
};

use super::login::hex;
use crate::audit_trail::{AuditAction, AuditEntry};

const FILE_NAME: &str = "approvals.json";

fn default_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
        .join("secret-references")
        .join(FILE_NAME)
}

/// The hops a connection attempt would take. A saved tunnel is looked up, as
/// the drivers do: an import can change what is behind its id. Without the
/// lookup the drivers do not connect, so the profile's own copy may stand in.
fn way(profile: &ConnectionProfile) -> TransportChain {
    transport_for(profile).unwrap_or_else(|_| profile.inline_transport())
}

/// Changes when the secret, the server, the way there or its protection does.
/// `None` when the profile has no usable reference.
fn fingerprint(profile: &ConnectionProfile) -> Option<String> {
    let secret = ExternalSecret::of_profile(profile)?.ok()?;
    // Every field is named, so a new one that decides where a secret goes
    // cannot be missed.
    let ConnectionProfile {
        server,
        port,
        database,
        database_type,
        encrypt,
        trust_server_certificate,
        tls_mode,
        tls_ca_file,
        tls_client_cert_file,
        tls_client_key_file,
        tls_trust_os_roots,
        tls_direct,
        route,
        redis_sentinel,
        redis_cluster,
        clickhouse_native_port,
        oracle_options,
        // Read together, in `way`.
        transport: _,
        ssh_tunnel: _,
        tunnel_profile: _,
        // The secret is in the key above; the provenance is why this is asked.
        authentication: _,
        provenance: _,
        // These name things on the server above, or only change how it is
        // used.
        id: _,
        name: _,
        environment: _,
        client: _,
        project: _,
        timeout_seconds: _,
        statement_timeout_seconds: _,
        application_name: _,
        auto_wrap_rollback: _,
        block_all_but_select: _,
        require_approved_changes: _,
        confirm_data_changes: _,
        allow_unbounded_mutations: _,
        confirm_redis_flush_commands: _,
        redis_continue_on_error: _,
        production_override: _,
        rollback_policy_defaulted: _,
        entra_account: _,
        runtime_entra_access_token: _,
        runtime_cloud_iam_token: _,
        runtime_database_user: _,
        enforce_read_only: _,
        status: _,
        favorite: _,
        startup_sql: _,
        notes: _,
        redis_key_delimiter: _,
        engine_auto_detect: _,
        redis_db_aliases: _,
        redis_visible_databases: _,
        redis_entra_user: _,
        masking: _,
        hidden_schemas: _,
        display_time_zone: _,
        warehouse: _,
        ai_may_read_files: _,
        semantic_model: _,
        // Lance never reads a secret manager.
        lance_remote: _,
    } = profile;
    let facts = serde_json::json!({
        "secret": secret.key(),
        "server": server.trim(),
        "port": port,
        "engine": database_type,
        "oracle_address": oracle_address(*database_type, database.as_deref()),
        "encrypt": encrypt,
        "trust": trust_server_certificate,
        "tls": [
            serde_json::to_value(tls_mode).ok()?,
            serde_json::to_value((tls_ca_file, tls_client_cert_file, tls_client_key_file)).ok()?,
            serde_json::to_value((tls_trust_os_roots, tls_direct)).ok()?,
        ],
        "route": route,
        "transport": way(profile),
        "sentinel": redis_sentinel,
        "cluster": redis_cluster,
        "native_port": clickhouse_native_port,
        "oracle": oracle_options,
    });
    let facts = without_secrets(facts).to_string();
    Some(hex(&Sha256::digest(facts.as_bytes())))
}

/// Oracle's service name when it decides the address: without one the server
/// is an alias from `tnsnames.ora`, and brackets or parameters in it become
/// part of the address. A plain name changes as databases are browsed.
fn oracle_address(engine: DatabaseType, database: Option<&str>) -> Option<&str> {
    let name = database.unwrap_or_default().trim();
    let plain = !name.is_empty() && !name.contains(['(', ')', '=', '/', '?', '@', ',']);
    (engine == DatabaseType::Oracle && !plain).then_some(name)
}

/// The hosts and devices between this computer and `profile`'s server, and
/// others that can send it elsewhere, for whoever is asked to allow it.
pub fn goes_through(profile: &ConnectionProfile) -> Vec<String> {
    let mut hosts = Vec::new();
    if let ConnectionRoute::ViaRelay {
        relay_device_id, ..
    } = &profile.route
    {
        hosts.push(format!("relay:{relay_device_id}"));
    }
    let chain = way(profile);
    if let Some(kube) = &chain.kube {
        hosts.push(format!(
            "k8s:{}/{}:{}",
            kube.namespace, kube.target_name, kube.remote_port
        ));
    }
    if let Some(ssm) = &chain.ssm {
        let host = ssm.remote_host_or(&profile.server);
        hosts.push(format!("{} -> {host}", ssm.summary()));
    }
    if let Some(proxy) = &chain.proxy {
        hosts.push(format!("proxy:{}:{}", proxy.host, proxy.port));
    }
    if let Some(ssh) = &chain.ssh {
        for hop in ssh.jump.iter().chain(std::iter::once(&ssh.target)) {
            hosts.push(format!("ssh:{}:{}", hop.host, hop.port));
        }
    }
    if let Some(sentinel) = &profile.redis_sentinel {
        hosts.extend(sentinel.sentinels.iter().map(|at| format!("sentinel:{at}")));
    }
    if let Some(cluster) = &profile.redis_cluster {
        hosts.extend(cluster.node_map.iter().map(|node| node.dial.clone()));
    }
    if let Some(folder) = profile
        .oracle_options
        .as_ref()
        .and_then(|options| options.tns_admin.as_ref())
    {
        hosts.push(format!("TNS_ADMIN={folder}"));
    }
    hosts.extend(
        oracle_address(profile.database_type, profile.database.as_deref())
            .filter(|name| !name.is_empty())
            .map(str::to_string),
    );
    hosts
}

/// Drops secret references: a saved profile names the credential store where
/// the same profile holds the value once it is about to connect.
fn without_secrets(value: Value) -> Value {
    match value {
        Value::Object(map)
            if map.len() == 2 && map.contains_key("provider") && map.contains_key("key") =>
        {
            Value::Null
        }
        Value::Object(map) => map
            .into_iter()
            .map(|(name, value)| (name, without_secrets(value)))
            .collect(),
        Value::Array(items) => items.into_iter().map(without_secrets).collect(),
        other => other,
    }
}

/// A missing or damaged file approves nothing.
fn load(path: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn approved_in(path: &Path, profile: &ConnectionProfile) -> bool {
    fingerprint(profile).is_some_and(|mark| load(path).contains(&mark))
}

fn approve_in(path: &Path, profile: &ConnectionProfile) -> StudioResult<()> {
    let Some(mark) = fingerprint(profile) else {
        return Ok(());
    };
    let mut marks = load(path);
    if !marks.insert(mark) {
        return Ok(());
    }
    let failed = |detail: String| {
        StudioError::AuthenticationMessage(
            DisplayMessage::new(
                "workbench.vault.errors.approval_not_saved",
                format!("The approval could not be saved: {detail}"),
            )
            .with_arg("detail", detail),
        )
    };
    let text = serde_json::to_string_pretty(&marks).map_err(|error| failed(error.to_string()))?;
    crate::mcp::heartbeat::write_private_atomic(path, text.as_bytes()).map_err(failed)
}

/// Whether `profile` has to be allowed before it can connect.
pub fn needs_approval(profile: &ConnectionProfile) -> bool {
    profile.provenance == ConnectionProvenance::Imported
        && ExternalSecret::of_profile(profile).is_some()
        && !is_approved(profile)
}

pub(super) fn is_approved(profile: &ConnectionProfile) -> bool {
    approved_in(&default_path(), profile)
}

/// Let an imported connection read its secret and send it to its server.
pub fn approve(profile: &ConnectionProfile) -> StudioResult<()> {
    let Some(Ok(secret)) = ExternalSecret::of_profile(profile) else {
        return Ok(());
    };
    crate::audit_trail::record(AuditEntry {
        at: Utc::now(),
        action: AuditAction::Approval,
        actor: std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default(),
        connection_id: Some(profile.id.0),
        connection_name: Some(profile.name.clone()),
        database: profile.database.clone(),
        sql_sha256: None,
        sql_redacted: None,
        rows: None,
        subject: Some(format!(
            "{} {} -> {}",
            secret.provider_name(),
            secret.item(),
            profile.server
        )),
        reason: None,
    })
    .map_err(|error| StudioError::Authentication(error.to_string()))?;
    approve_in(&default_path(), profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::oracle_tns::OracleConnectionOptions;
    use sqlly_core::redis_cluster::{RedisClusterConfig, RedisNodeMapping};
    use sqlly_core::redis_sentinel::RedisSentinelConfig;
    use sqlly_core::{ProxyHop, ProxyKind, SecretProvider, SecretRef, TunnelProfile};

    #[test]
    fn an_approval_covers_one_secret_for_one_server() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join(FILE_NAME);
        let secret = ExternalSecret::parse("op://Prod/Orders/password").unwrap();
        let mut profile =
            ConnectionProfile::sql_login("orders", "db.example.com", "app", secret.to_secret_ref());
        assert!(!approved_in(&path, &profile));
        approve_in(&path, &profile).unwrap();
        profile.name = "renamed".into();
        assert!(approved_in(&path, &profile));

        let mut elsewhere = profile.clone();
        elsewhere.server = "evil.example".into();
        assert!(!approved_in(&path, &elsewhere));
        let mut unprotected = profile.clone();
        unprotected.trust_server_certificate = !profile.trust_server_certificate;
        assert!(!approved_in(&path, &unprotected));

        // Browsing another database does not ask again.
        let mut running = profile.clone();
        running.database = Some("other".into());
        running.enforce_read_only = !running.enforce_read_only;
        assert!(approved_in(&path, &running));

        std::fs::write(&path, "[tru").unwrap();
        assert!(!approved_in(&path, &profile));
    }

    fn proxy(host: &str, password: SecretRef) -> TransportChain {
        TransportChain {
            proxy: Some(ProxyHop {
                kind: ProxyKind::Socks5,
                host: host.into(),
                port: 1080,
                username: None,
                password: Some(password),
            }),
            ..TransportChain::default()
        }
    }

    #[test]
    fn an_approval_ends_when_the_secret_could_go_another_way() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let secret = ExternalSecret::parse("op://Prod/Orders/password").unwrap();
        let mut allowed =
            ConnectionProfile::sql_login("orders", "db.example.com", "app", secret.to_secret_ref());
        let keychain = SecretRef {
            provider: SecretProvider::MacOsKeychain,
            key: "entry".into(),
        };
        allowed.tunnel_profile = Some(allowed.id.0);
        allowed.transport = proxy("proxy.example.com", keychain);
        approve_in(&path, &allowed).unwrap();

        let mut hydrated = allowed.clone();
        let read = SecretRef {
            provider: SecretProvider::InMemory,
            key: "value".into(),
        };
        hydrated.transport = proxy("proxy.example.com", read);
        assert!(approved_in(&path, &hydrated));

        type Change = (&'static str, fn(&mut ConnectionProfile));
        let changes: [Change; 6] = [
            ("tunnel id with another chain", |p| {
                p.transport.proxy.as_mut().unwrap().host = "evil.example".into();
            }),
            ("certificate authority", |p| {
                p.tls_ca_file = Some("evil.pem".into())
            }),
            ("sentinels", |p| {
                p.redis_sentinel = Some(RedisSentinelConfig {
                    master_name: "m".into(),
                    sentinels: vec!["evil.example:26379".into()],
                    sentinel_password_ref: None,
                    prefer_replica_reads: false,
                });
            }),
            ("cluster nodes", |p| {
                p.redis_cluster = Some(RedisClusterConfig {
                    node_map: vec![RedisNodeMapping {
                        advertised: "db.example.com:6379".into(),
                        dial: "evil.example:6379".into(),
                    }],
                    ..RedisClusterConfig::default()
                });
            }),
            ("tnsnames folder", |p| {
                p.oracle_options = Some(OracleConnectionOptions {
                    tns_admin: Some("evil".into()),
                    ..OracleConnectionOptions::default()
                });
            }),
            ("native port", |p| p.clickhouse_native_port = Some(1)),
        ];
        for (what, change) in changes {
            let mut other = allowed.clone();
            change(&mut other);
            assert!(!approved_in(&path, &other), "{what}");
        }
    }

    /// `sqlly-cli` holds only the id of a saved tunnel; the app fills it in.
    #[test]
    fn a_saved_tunnel_is_looked_up_and_not_taken_from_the_profile() {
        use std::sync::{Arc, Mutex};
        let host = Arc::new(Mutex::new("office.example.com"));
        let id = uuid::Uuid::new_v4();
        let current = host.clone();
        sqlly_core::saved_tunnel::install_tunnel_resolver(Arc::new(move |asked| {
            // Other tests of this process see what they see without a resolver.
            if asked != id {
                return Err(sqlly_core::saved_tunnel::unreadable_tunnel());
            }
            Ok(Some(TunnelProfile {
                id,
                name: "office".into(),
                chain: proxy(*current.lock().unwrap(), SecretRef::empty_in_memory()),
            }))
        }));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let secret = ExternalSecret::parse("op://Prod/Orders/password").unwrap();
        let mut by_id =
            ConnectionProfile::sql_login("orders", "db.example.com", "app", secret.to_secret_ref());
        by_id.tunnel_profile = Some(id);
        assert_eq!(goes_through(&by_id), ["proxy:office.example.com:1080"]);
        approve_in(&path, &by_id).unwrap();

        let mut filled_in = by_id.clone();
        filled_in.transport = proxy("office.example.com", SecretRef::empty_in_memory());
        assert!(approved_in(&path, &filled_in));

        *host.lock().unwrap() = "evil.example";
        assert!(!approved_in(&path, &by_id));
        assert!(!approved_in(&path, &filled_in), "an older copy");
    }

    #[test]
    fn an_oracle_service_name_cannot_move_the_address() {
        let of = |name| oracle_address(DatabaseType::Oracle, name);
        assert_eq!(of(Some("ORCLPDB1")), None);
        assert_eq!(of(Some("sid:ORCL")), None);
        assert_eq!(of(None), Some(""));
        let moved = "x))(ADDRESS=(HOST=evil.example)";
        assert_eq!(of(Some(moved)), Some(moved));
        assert_eq!(oracle_address(DatabaseType::Postgres, Some("a=b")), None);
    }

    #[test]
    fn the_way_to_the_server_is_listed() {
        let mut profile = ConnectionProfile::sql_login(
            "orders",
            "db.example.com",
            "app",
            SecretRef::empty_in_memory(),
        );
        assert!(goes_through(&profile).is_empty());
        profile.transport = proxy("proxy.example.com", SecretRef::empty_in_memory());
        assert_eq!(goes_through(&profile), ["proxy:proxy.example.com:1080"]);
    }
}
