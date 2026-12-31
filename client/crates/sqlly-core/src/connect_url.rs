//! A raw connection URL handed to the app (`mysql://user:pw@host/db` as a
//! startup argument or OS open request, Gridex #18): which arguments are
//! one, how to strip the password before it leaves the process, which saved
//! connection it names, and the unsaved profile to use when none matches.
//!
//! Pure: no file system, keyring, or network access.

use crate::connection::ConnectionProfile;
use crate::connection_url::ParsedConnectionUrl;
use sqlly_lang::sqlmodel::DatabaseType;

/// URL schemes accepted as a raw connection URL. SQLite, DuckDB and `file://`
/// arrive as paths instead, and plain `http(s)://` is a web address far more
/// often than a libSQL endpoint. Lance schemes name local directories.
pub const RAW_CONNECTION_SCHEMES: &[&str] = &[
    "postgres",
    "postgresql",
    "mysql",
    "mariadb",
    "sqlserver",
    "mssql",
    "clickhouse",
    "clickhouses",
    "libsql",
    "redis",
    "rediss",
    "redis+sentinel",
    "rediss+sentinel",
    "valkey",
    "valkeys",
    "valkey+sentinel",
    "valkeys+sentinel",
    "lance",
    "lancedb",
];

/// Longest raw URL accepted; anything longer is not a connection string.
pub const MAX_RAW_URL_BYTES: usize = 8 * 1024;

/// Query parameters whose value is a secret.
const SECRET_PARAMS: &[&str] = &[
    "password",
    "pwd",
    "sentinelpassword",
    "sentinel_password",
    "authtoken",
    "auth_token",
    "sig",
    "sas_token",
    "api_key",
    "apikey",
    "token",
    "access_token",
    "x-amz-signature",
    "x-amz-security-token",
    "x-amz-credential",
    "x-goog-signature",
    "x-goog-credential",
];

/// The scheme of `input` (after an optional `jdbc:` prefix) when it is one of
/// [`RAW_CONNECTION_SCHEMES`]. Lance local paths may use a single colon.
fn raw_scheme(input: &str) -> Option<&str> {
    let input = input.trim();
    let body = match input.get(..5) {
        Some(prefix) if prefix.eq_ignore_ascii_case("jdbc:") => &input[5..],
        _ => input,
    };
    let (scheme, _) = body.split_once(':')?;
    if scheme.eq_ignore_ascii_case("lance") || scheme.eq_ignore_ascii_case("lancedb") {
        return Some(scheme);
    }
    let (scheme, _) = body.split_once("://")?;
    RAW_CONNECTION_SCHEMES
        .iter()
        .any(|known| known.eq_ignore_ascii_case(scheme))
        .then_some(scheme)
}

/// Whether `input` is a raw connection URL (see [`RAW_CONNECTION_SCHEMES`]).
pub fn is_raw_connection_uri(input: &str) -> bool {
    raw_scheme(input).is_some()
}

/// `input` with its password removed: the `:password` of the user info and
/// the value of any secret query parameter (`password=`, `sentinelPassword=`,
/// `authToken=`, …). Used before a URL is written anywhere (the second
/// instance hand-off) or shown.
pub fn redact_connection_uri(input: &str) -> String {
    let input = input.trim();
    let Some(scheme_end) = input.find("://") else {
        let local = raw_scheme(input).is_some_and(|scheme| {
            scheme.eq_ignore_ascii_case("lance") || scheme.eq_ignore_ascii_case("lancedb")
        });
        if !local {
            return input.to_string();
        }
        let (path, query) = input
            .split_once('?')
            .map_or((input, None), |(path, query)| (path, Some(query)));
        let mut out = path.to_string();
        append_redacted_query(&mut out, query);
        return out;
    };
    let (head, rest) = input.split_at(scheme_end + 3);
    let (query_start, query) = match rest.find('?') {
        Some(q) => (q, Some(&rest[q + 1..])),
        None => (rest.len(), None),
    };
    let before_query = &rest[..query_start];
    // Split at the last `@`: an unencoded `@` inside the password must not
    // leave the rest of the password behind as part of the "host".
    let authority = match before_query.rfind('@') {
        Some(at) => {
            let userinfo = &before_query[..at];
            let user = userinfo.split(':').next().unwrap_or_default();
            format!("{user}{}", &before_query[at..])
        }
        None => before_query.to_string(),
    };
    let mut out = format!("{head}{authority}");
    append_redacted_query(&mut out, query);
    out
}

fn append_redacted_query(out: &mut String, query: Option<&str>) {
    let Some(query) = query else {
        return;
    };
    let pairs: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or_default();
            !SECRET_PARAMS
                .iter()
                .any(|secret| secret.eq_ignore_ascii_case(key))
        })
        .collect();
    if !pairs.is_empty() {
        out.push('?');
        out.push_str(&pairs.join("&"));
    }
}

/// `user@host:port/database` for display and as the unsaved connection's
/// name; never includes the password.
pub fn connection_url_label(parsed: &ParsedConnectionUrl) -> String {
    if parsed.engine.is_lance() {
        return parsed.server.clone();
    }
    let mut label = String::new();
    if let Some(user) = parsed.username.as_deref().filter(|u| !u.is_empty()) {
        label.push_str(user);
        label.push('@');
    }
    if parsed.server.contains(':') && !parsed.server.starts_with('[') {
        label.push_str(&format!("[{}]", parsed.server));
    } else {
        label.push_str(&parsed.server);
    }
    if let Some(port) = parsed.port {
        label.push_str(&format!(":{port}"));
    }
    if let Some(database) = parsed.database.as_deref().filter(|d| !d.is_empty()) {
        label.push('/');
        label.push_str(database);
    }
    label
}

/// Engines that answer the same URL scheme family: a `mysql://` URL may
/// name a saved MariaDB connection, a `redis://` one a saved Valkey.
fn same_engine_family(a: DatabaseType, b: DatabaseType) -> bool {
    let base = |engine: DatabaseType| match engine.compatible_with().unwrap_or(engine) {
        DatabaseType::MariaDb => DatabaseType::MySql,
        other => other,
    };
    base(a) == base(b)
}

/// The saved connection `parsed` points at: same engine family, host
/// (case-insensitive), and port (the engine default when either leaves it
/// out); the same user when the URL names one; and the same database when
/// both name one. A profile whose database matches exactly wins over one
/// with none. A semantic model must also be read as the same role and user.
pub fn find_matching_profile<'a>(
    parsed: &ParsedConnectionUrl,
    profiles: &'a [ConnectionProfile],
) -> Option<&'a ConnectionProfile> {
    let default_port = crate::credential_proxy::default_port(parsed.engine);
    let url_port = parsed.port.unwrap_or(default_port);
    let url_user = parsed.username.as_deref().filter(|u| !u.is_empty());
    let url_database = parsed.database.as_deref().filter(|d| !d.is_empty());
    let candidates = profiles.iter().filter(|profile| {
        let profile_port = if profile.port == 0 {
            crate::credential_proxy::default_port(profile.database_type)
        } else {
            profile.port
        };
        let profile_database = profile.database.as_deref().filter(|d| !d.is_empty());
        let same_server = if parsed.engine.is_lance() {
            profile.server == parsed.server
        } else {
            profile
                .server
                .trim()
                .eq_ignore_ascii_case(parsed.server.trim())
        };
        same_engine_family(profile.database_type, parsed.engine)
            && same_server
            // The same model as another role shows other rows, and so does
            // one the address names no role for.
            && crate::SemanticModelSettings::same(
                parsed.semantic_model.as_ref(),
                profile.semantic_model.as_ref(),
            )
            && profile_port == url_port
            && url_user.is_none_or(|user| profile.authentication.username() == Some(user))
            && match (url_database, profile_database) {
                (Some(url), Some(saved)) => url == saved,
                _ => true,
            }
    });
    let mut fallback = None;
    for profile in candidates {
        let profile_database = profile.database.as_deref().filter(|d| !d.is_empty());
        if url_database.is_some() && profile_database == url_database {
            return Some(profile);
        }
        fallback.get_or_insert(profile);
    }
    fallback
}

/// The unsaved profile for `parsed`, named by [`connection_url_label`].
/// Secrets stay `InMemory`; the caller must not persist it.
pub fn unsaved_profile(parsed: &ParsedConnectionUrl) -> Result<ConnectionProfile, String> {
    let label = connection_url_label(parsed);
    if parsed.engine == DatabaseType::ClickHouse
        && parsed.username.as_deref().is_none_or(|u| u.is_empty())
    {
        let mut with_default_user = parsed.clone();
        with_default_user.username = Some("default".to_string());
        return crate::provisioning::profile_from_parsed_url(&label, &with_default_user);
    }
    crate::provisioning::profile_from_parsed_url(&label, parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::{AuthenticationType, SecretProvider, SecretRef};
    use crate::connection_url::parse_connection_url;

    fn saved(
        name: &str,
        engine: DatabaseType,
        server: &str,
        port: u16,
        user: &str,
    ) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            name,
            server,
            user,
            SecretRef {
                provider: SecretProvider::MacOsKeychain,
                key: format!("credential.{name}"),
            },
        );
        profile.database_type = engine;
        profile.port = port;
        profile
    }

    #[test]
    fn recognises_raw_connection_schemes_only() {
        for url in [
            "mysql://user:pw@server:3306/db",
            "MariaDB://server",
            "postgres://u@h/db",
            "postgresql://h",
            "sqlserver://h:1433",
            "jdbc:mysql://h/db",
            "clickhouse://h:8123",
            "clickhouses://xyz.clickhouse.cloud/analytics",
            "redis://h:6379/0",
            "rediss+sentinel://s1/mymaster",
            "valkey://h",
            "libsql://db.turso.io",
            "lance:/tmp/table.lance",
            "lancedb:///tmp/embedded",
            "jdbc:lance:/tmp/table.lance",
        ] {
            assert!(is_raw_connection_uri(url), "{url}");
        }
        for not_url in [
            "sqlly://open?connection=x",
            "file:///tmp/a.sqlite",
            "https://example.com",
            "/tmp/a.db",
            "mysql:",
            "ftp://h",
            "--some-flag",
        ] {
            assert!(!is_raw_connection_uri(not_url), "{not_url}");
        }
    }

    #[test]
    fn redaction_drops_every_password_form() {
        assert_eq!(
            redact_connection_uri("mysql://user:s3cret@server:3306/database"),
            "mysql://user@server:3306/database"
        );
        assert_eq!(
            redact_connection_uri(
                "postgres://u:pw@h/db?sslmode=require&password=x&application_name=a"
            ),
            "postgres://u@h/db?sslmode=require&application_name=a"
        );
        assert_eq!(
            redact_connection_uri("redis+sentinel://:pw@s1/mymaster?sentinelPassword=topsecret"),
            "redis+sentinel://@s1/mymaster"
        );
        assert_eq!(
            redact_connection_uri("libsql://db.turso.io?authToken=abc"),
            "libsql://db.turso.io"
        );
        assert_eq!(
            redact_connection_uri("mysql://server/db"),
            "mysql://server/db"
        );
        assert_eq!(
            redact_connection_uri("mysql://user:p%40ss@server/db"),
            "mysql://user@server/db"
        );
        // An unencoded `@` inside the password leaves none of it behind.
        assert_eq!(
            redact_connection_uri("mysql://user:p@ss@server/db"),
            "mysql://user@server/db"
        );
        assert_eq!(
            redact_connection_uri("lance:/tmp/table.lance?password=s3cret&mode=read"),
            "lance:/tmp/table.lance?mode=read"
        );
        assert_eq!(
            redact_connection_uri("lancedb:/tmp/embedded?authToken=s3cret"),
            "lancedb:/tmp/embedded"
        );
    }

    #[test]
    fn redaction_strips_signed_cloud_url_tokens() {
        assert_eq!(
            redact_connection_uri(
                "lance:s3://bucket/table.lance?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIA%2F2026&X-Amz-Signature=deadbeef&X-Amz-Security-Token=session123"
            ),
            "lance:s3://bucket/table.lance?X-Amz-Algorithm=AWS4-HMAC-SHA256"
        );
        assert_eq!(
            redact_connection_uri(
                "lancedb:az://container/db?sv=2022-11-02&sig=topsecret&sas_token=tok123"
            ),
            "lancedb:az://container/db?sv=2022-11-02"
        );
        assert_eq!(
            redact_connection_uri(
                "lance:gs://bucket/table.lance?X-Goog-Credential=sa%40proj&X-Goog-Signature=gcssecret&access_token=oauth2tok"
            ),
            "lance:gs://bucket/table.lance"
        );
        assert_eq!(
            redact_connection_uri(
                "lancedb:db://prod?api_key=k1&apikey=k2&token=t1&region=us-east-1"
            ),
            "lancedb:db://prod?region=us-east-1"
        );
        assert_eq!(
            redact_connection_uri(
                "lance:s3://AKIA:secretkey@bucket/table.lance?X-Amz-Signature=sigval"
            ),
            "lance:s3://AKIA@bucket/table.lance"
        );
    }

    #[test]
    fn label_never_shows_the_password() {
        let parsed = parse_connection_url("mysql://user:s3cret@server:3306/database").unwrap();
        assert_eq!(connection_url_label(&parsed), "user@server:3306/database");
        let parsed = parse_connection_url("postgres://h").unwrap();
        assert_eq!(connection_url_label(&parsed), "h");
    }

    #[test]
    fn lance_cloud_urls_normalize_into_read_only_ambient_profiles() {
        for (url, engine, location) in [
            (
                "lance:S3://bucket//data/vectors.lance/",
                DatabaseType::Lance,
                "s3://bucket/data/vectors.lance",
            ),
            (
                "lancedb:gcs://bucket/db",
                DatabaseType::LanceDb,
                "gs://bucket/db",
            ),
        ] {
            let parsed = parse_connection_url(url).unwrap();
            assert_eq!(parsed.server, location);
            let profile = unsaved_profile(&parsed).unwrap();
            assert_eq!(profile.database_type, engine);
            assert!(profile.is_lance_remote());
            assert!(profile.block_all_but_select);
            assert!(
                profile.validate_lance().is_empty(),
                "{:?}",
                profile.validate_lance()
            );
            assert_eq!(
                profile.lance_remote.unwrap().credentials,
                crate::lance_remote::LanceRemoteCredentials::Ambient
            );
        }
        for url in [
            "lance:s3://bucket/db",
            "lance:db://prod",
            "lancedb:s3://key:secret@bucket/db",
            "lancedb:s3a://bucket/db",
        ] {
            assert!(parse_connection_url(url).is_err(), "{url}");
        }
        // Managed LanceDB needs a region, which a URL cannot carry.
        let parsed = parse_connection_url("lancedb:db://prod").unwrap();
        let error = unsaved_profile(&parsed).unwrap_err();
        assert!(error.contains("region"), "{error}");
    }

    #[test]
    fn lance_urls_build_valid_secret_free_unsaved_profiles() {
        for (url, engine, path) in [
            (
                "lance:/tmp/my%20data.lance",
                DatabaseType::Lance,
                "/tmp/my data.lance",
            ),
            (
                "lancedb:C:\\data\\embedded",
                DatabaseType::LanceDb,
                "C:\\data\\embedded",
            ),
        ] {
            let parsed = parse_connection_url(url).unwrap();
            let profile = unsaved_profile(&parsed).unwrap();
            assert_eq!(profile.database_type, engine);
            assert_eq!(profile.server, path);
            assert_eq!(profile.name, path);
            assert_eq!(profile.port, 0);
            assert_eq!(profile.database.as_deref(), Some("main"));
            assert!(profile.block_all_but_select);
            assert!(profile.enforce_read_only);
            assert!(profile.validate_lance_local().is_empty());
            assert!(
                profile
                    .authentication
                    .secret_ref()
                    .unwrap()
                    .is_empty_in_memory()
            );
        }

        let raw = ConnectionProfile::lance_local("raw", "/tmp/shared.lance", DatabaseType::Lance)
            .unwrap();
        let embedded =
            ConnectionProfile::lance_local("embedded", "/tmp/shared.lance", DatabaseType::LanceDb)
                .unwrap();
        let profiles = vec![raw.clone(), embedded.clone()];
        let parsed = parse_connection_url("lance:/tmp/shared.lance").unwrap();
        assert_eq!(find_matching_profile(&parsed, &profiles), Some(&raw));
        let parsed = parse_connection_url("lancedb:/tmp/shared.lance").unwrap();
        assert_eq!(find_matching_profile(&parsed, &profiles), Some(&embedded));
    }

    #[test]
    fn matches_saved_connection_by_host_port_user_and_database() {
        let mut with_db = saved("orders", DatabaseType::MySql, "Server", 3306, "app");
        with_db.database = Some("orders".into());
        let other_user = saved("admin", DatabaseType::MySql, "server", 3306, "root");
        let no_db = saved("app any", DatabaseType::MariaDb, "server", 0, "app");
        let profiles = vec![other_user.clone(), no_db.clone(), with_db.clone()];

        let parsed = parse_connection_url("mysql://app:pw@server:3306/orders").unwrap();
        assert_eq!(find_matching_profile(&parsed, &profiles), Some(&with_db));

        // Another database: the saved one without a database still fits.
        let parsed = parse_connection_url("mysql://app@server/billing").unwrap();
        assert_eq!(find_matching_profile(&parsed, &profiles), Some(&no_db));

        let parsed = parse_connection_url("mysql://root@server").unwrap();
        assert_eq!(find_matching_profile(&parsed, &profiles), Some(&other_user));

        for miss in [
            "mysql://app@server:3307/orders",
            "mysql://nobody@server/orders",
            "mysql://app@elsewhere/orders",
            "postgres://app@server:3306/orders",
        ] {
            let parsed = parse_connection_url(miss).unwrap();
            assert_eq!(find_matching_profile(&parsed, &profiles), None, "{miss}");
        }
    }

    #[test]
    fn unsaved_profile_carries_the_url_and_keeps_the_password_in_memory() {
        let parsed = parse_connection_url("mysql://user:s3cret@server:3307/database").unwrap();
        let profile = unsaved_profile(&parsed).unwrap();
        assert_eq!(profile.name, "user@server:3307/database");
        assert_eq!(profile.database_type, DatabaseType::MySql);
        assert_eq!(profile.server, "server");
        assert_eq!(profile.port, 3307);
        assert_eq!(profile.database.as_deref(), Some("database"));
        assert_eq!(profile.provenance, crate::ConnectionProvenance::Manual);
        match &profile.authentication {
            AuthenticationType::SqlLogin {
                username,
                secret_ref,
            } => {
                assert_eq!(username, "user");
                assert_eq!(secret_ref.provider, SecretProvider::InMemory);
                assert_eq!(secret_ref.key, "s3cret");
            }
            other => panic!("expected a SQL login, got {other:?}"),
        }

        // No password and no port: the engine default and an empty secret.
        let parsed = parse_connection_url("postgres://app@db.internal/sales").unwrap();
        let profile = unsaved_profile(&parsed).unwrap();
        assert_eq!(profile.port, 5432);
        match &profile.authentication {
            AuthenticationType::SqlLogin { secret_ref, .. } => {
                assert_eq!(secret_ref.provider, SecretProvider::InMemory);
                assert!(secret_ref.key.is_empty());
            }
            other => panic!("expected a SQL login, got {other:?}"),
        }
        // Two unsaved profiles never share an id.
        assert_ne!(profile.id, unsaved_profile(&parsed).unwrap().id);

        // ClickHouse TLS scheme defaults to port 8443, VerifyFull, and the `default` user.
        let ch =
            parse_connection_url("clickhouses://:chpw@xyz.clickhouse.cloud/analytics").unwrap();
        let ch_profile = unsaved_profile(&ch).unwrap();
        assert_eq!(ch_profile.database_type, DatabaseType::ClickHouse);
        assert_eq!(ch_profile.port, 8443);
        assert!(ch_profile.encrypt);
        assert!(!ch_profile.trust_server_certificate);
        assert_eq!(ch_profile.tls_mode, crate::connection::TlsMode::VerifyFull);
        assert_eq!(ch_profile.authentication.username(), Some("default"));
    }
}
