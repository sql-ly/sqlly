//! From a connection profile to the driver's options.

use std::path::PathBuf;
use std::time::Duration;

use mongodb::options::{ClientOptions, Tls, TlsOptions};
use sqlly_core::{AuthenticationType, ConnectionProfile, TlsMode};

use super::store_error;
use crate::StoreError;

/// The server refuses a longer application name.
const MAX_APP_NAME: usize = 128;

pub(super) async fn client_options(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<ClientOptions, StoreError> {
    // Going straight to the server would not be what the profile says.
    if !profile.inline_transport().is_empty() || profile.tunnel_profile.is_some() {
        return Err(StoreError::Failed(
            "SQLly cannot reach MongoDB through a tunnel or proxy. Open the tunnel outside SQLly and connect to its local port."
                .to_string(),
        ));
    }
    let tls = tls(profile)?;
    let uri = uri(profile, password)?;
    // Resolves the servers behind a `mongodb+srv://` name.
    let mut options = ClientOptions::parse(&uri)
        .await
        .map_err(|error| store_error(&error, password.unwrap_or_default()))?;
    options.tls = Some(tls);
    let mut name = profile.application_name.trim();
    if name.is_empty() {
        name = "SQLly";
    }
    let end = (0..=name.len().min(MAX_APP_NAME))
        .rev()
        .find(|at| name.is_char_boundary(*at))
        .unwrap_or(0);
    options.app_name = Some(name[..end].to_string());
    let timeout = Duration::from_secs(profile.timeout_seconds.max(1));
    options.connect_timeout = Some(timeout);
    options.server_selection_timeout = Some(timeout);
    options.max_pool_size = Some(4);
    // The driver sends a command again when the server says it is overloaded,
    // whether it reads or writes. That is for the user to decide.
    options.retry_writes = Some(false);
    // One address and no replica set name means that very server, as in the
    // shell. Otherwise a member that knows itself by another name, as in a
    // container, is never reached.
    if options.direct_connection.is_none()
        && options.hosts.len() == 1
        && options.repl_set_name.is_none()
        && options.load_balanced != Some(true)
        && !is_srv(&uri)
    {
        options.direct_connection = Some(true);
    }
    Ok(options)
}

fn is_srv(uri: &str) -> bool {
    uri.starts_with("mongodb+srv://")
}

fn encoded(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The connection string with the user put in. It holds the password, so it
/// never leaves this module.
fn uri(profile: &ConnectionProfile, password: Option<&str>) -> Result<String, StoreError> {
    let failed = |text: &str| Err(StoreError::Failed(text.to_string()));
    let server = profile.server.trim();
    if server.is_empty() {
        return failed("the connection has no server");
    }
    let username = match &profile.authentication {
        AuthenticationType::SqlLogin { username, .. } => username.trim(),
        _ => return failed("MongoDB signs in with a user name and password, or a certificate"),
    };
    // `path` is the database the user is defined in, unless an option says.
    let (scheme, hosts, path, mut query) = match server.split_once("://") {
        Some((scheme, rest)) => {
            let scheme = scheme.to_ascii_lowercase();
            if !matches!(scheme.as_str(), "mongodb" | "mongodb+srv") {
                return failed("the server address starts with mongodb:// or mongodb+srv://");
            }
            let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
            let (hosts, path) = address.split_once('/').unwrap_or((address, ""));
            if rest.contains('@') {
                return failed(
                    "the server address holds a user name; put it in the user name and password fields",
                );
            }
            // The TLS settings replace these, so they would do nothing.
            if query.split('&').any(|option| {
                let option = option.to_ascii_lowercase();
                option.starts_with("tls") || option.starts_with("ssl")
            }) {
                return failed(
                    "the server address holds TLS options; remove them and use the TLS settings",
                );
            }
            (
                scheme,
                hosts.to_string(),
                path.to_string(),
                query.to_string(),
            )
        }
        None => {
            let hosts: Vec<String> = server
                .split(',')
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .map(|host| host_and_port(host, profile.port))
                .collect();
            (
                "mongodb".to_string(),
                hosts.join(","),
                String::new(),
                String::new(),
            )
        }
    };
    let has_mechanism = query.to_ascii_lowercase().contains("authmechanism=");
    let certificate_sign_in = query.to_ascii_uppercase().contains("MONGODB-X509")
        || (username.is_empty() && !has_mechanism && profile.tls_client_cert_file.is_some());
    if certificate_sign_in {
        if profile.tls_client_cert_file.is_none() {
            return failed("signing in with X.509 needs a client certificate in the TLS settings");
        }
        if profile.effective_tls_mode() == TlsMode::Disable {
            return failed("signing in with X.509 needs TLS; choose a TLS mode");
        }
        if !has_mechanism {
            if !query.is_empty() {
                query.push('&');
            }
            query.push_str("authMechanism=MONGODB-X509");
        }
    }
    let user = match (username, password) {
        ("", _) => String::new(),
        // The server refuses a password beside a certificate.
        (user, Some(password)) if !certificate_sign_in => {
            format!("{}:{}@", encoded(user), encoded(password))
        }
        (user, _) => format!("{}@", encoded(user)),
    };
    Ok(format!("{scheme}://{user}{hosts}/{path}?{query}"))
}

fn host_and_port(host: &str, port: u16) -> String {
    let port = if port == 0 { 27017 } else { port };
    match host.matches(':').count() {
        0 => format!("{host}:{port}"),
        // `host:port`
        1 => host.to_string(),
        _ if host.starts_with('[') && !host.ends_with(']') => host.to_string(),
        _ if host.starts_with('[') => format!("{host}:{port}"),
        _ => format!("[{host}]:{port}"),
    }
}

fn tls(profile: &ConnectionProfile) -> Result<Tls, StoreError> {
    let mode = profile.effective_tls_mode();
    if mode == TlsMode::Disable {
        return Ok(Tls::Disabled);
    }
    if profile.tls_trust_os_roots && profile.tls_ca_file.is_none() && mode != TlsMode::Require {
        return Err(StoreError::Failed(
            "SQLly cannot use this computer's own list of certificates for MongoDB. Choose a CA file instead."
                .to_string(),
        ));
    }
    // The driver cannot check the chain without the host name, so VerifyCa
    // checks both: never less than was asked for.
    let options = TlsOptions::builder()
        .ca_file_path(profile.tls_ca_file.clone())
        .cert_key_file_path(certificate(profile)?)
        .allow_invalid_certificates((mode == TlsMode::Require).then_some(true))
        .build();
    Ok(Tls::Enabled(options))
}

/// The driver takes the certificate and its key from one file. SQLly does not
/// write a private key to disk to join them.
fn certificate(profile: &ConnectionProfile) -> Result<Option<PathBuf>, StoreError> {
    match (&profile.tls_client_cert_file, &profile.tls_client_key_file) {
        (Some(certificate), Some(key)) if certificate != key => Err(StoreError::Failed(
            "MongoDB needs the client certificate and its key in one PEM file. Put both in one file and choose it for both."
                .to_string(),
        )),
        (Some(certificate), _) => Ok(Some(certificate.clone())),
        (None, Some(_)) => Err(StoreError::Failed(
            "a client key is chosen, but no client certificate".to_string(),
        )),
        (None, None) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::SecretRef;

    fn profile(server: &str, username: &str) -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::sql_login("t", server, username, SecretRef::empty_in_memory());
        profile.port = 27018;
        profile.tls_mode = TlsMode::VerifyFull;
        profile
    }

    #[test]
    fn addresses_become_connection_strings() {
        for (server, username, expected) in [
            ("db1", "", "mongodb://db1:27018/?"),
            ("db1, db2:5", "", "mongodb://db1:27018,db2:5/?"),
            ("::1", "", "mongodb://[::1]:27018/?"),
            ("db1", "a@b", "mongodb://a%40b:p%2F%3A@db1:27018/?"),
            (
                "mongodb+srv://c.example.net/?authSource=shop",
                "ana",
                "mongodb+srv://ana:p%2F%3A@c.example.net/?authSource=shop",
            ),
            // The user is defined in `shop`.
            (
                "mongodb://db1/shop",
                "ana",
                "mongodb://ana:p%2F%3A@db1/shop?",
            ),
        ] {
            assert_eq!(
                uri(&profile(server, username), Some("p/:")).unwrap(),
                expected
            );
        }
        for server in [
            "",
            "http://x",
            "mongodb://ana:pw@db1/",
            "mongodb://db1/?tls=true",
            "mongodb://db1/?w=1&ssl=true",
        ] {
            assert!(uri(&profile(server, "ana"), Some("p")).is_err(), "{server}");
        }
    }

    #[test]
    fn a_certificate_without_a_user_signs_in_with_x509() {
        let mut p = profile("db1", "");
        p.tls_client_cert_file = Some("/c.pem".into());
        assert_eq!(
            uri(&p, Some("ignored")).unwrap(),
            "mongodb://db1:27018/?authMechanism=MONGODB-X509"
        );
        p.tls_mode = TlsMode::Disable;
        assert!(uri(&p, None).is_err());
        // With a user the certificate is only for TLS.
        let mut p = profile("db1", "ana");
        p.tls_client_cert_file = Some("/c.pem".into());
        assert_eq!(uri(&p, Some("x")).unwrap(), "mongodb://ana:x@db1:27018/?");
        let p = profile("mongodb://db1/?authMechanism=MONGODB-X509", "CN=ana");
        assert!(uri(&p, None).is_err());
    }

    #[test]
    fn tls_is_never_looser_than_the_profile() {
        let mut p = profile("db1", "");
        let enabled = |p: &ConnectionProfile| match tls(p).unwrap() {
            Tls::Enabled(options) => options,
            other => panic!("{other:?}"),
        };
        assert_eq!(enabled(&p).allow_invalid_certificates, None);
        p.tls_mode = TlsMode::VerifyCa;
        assert_eq!(enabled(&p).allow_invalid_certificates, None);
        p.tls_mode = TlsMode::Require;
        assert_eq!(enabled(&p).allow_invalid_certificates, Some(true));
        p.tls_mode = TlsMode::Disable;
        assert!(matches!(tls(&p).unwrap(), Tls::Disabled));
        p.tls_mode = TlsMode::VerifyFull;
        p.tls_client_cert_file = Some("/c.pem".into());
        p.tls_client_key_file = Some("/k.pem".into());
        assert!(tls(&p).is_err());
        p.tls_client_key_file = Some("/c.pem".into());
        assert_eq!(enabled(&p).cert_key_file_path, Some("/c.pem".into()));
        p.tls_trust_os_roots = true;
        assert!(tls(&p).is_err());
    }

    #[tokio::test]
    async fn the_driver_repeats_no_command() {
        let mut p = crate::shared::test_profile("127.0.0.1", "");
        p.database_type = sqlly_core::DatabaseType::MongoDb;
        let options = client_options(&p, None).await.unwrap();
        assert_eq!(options.retry_writes, Some(false));
    }
}
