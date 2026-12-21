//! URLs, JDBC strings and SQLAlchemy URLs for the cloud warehouses.
//!
//! These are claimed before the general URL reader, whose `https://` rule
//! means libSQL. Only hosts that pass [`is_warehouse_host`] are claimed, so a
//! look-alike host keeps its old meaning and never becomes a place a
//! warehouse token is sent.

use std::path::PathBuf;

use percent_encoding::percent_decode_str;
use sqlly_lang::sqlmodel::DatabaseType;

use crate::connection_url::{ParseUrlError, ParsedConnectionUrl};
use crate::warehouse::{
    BigQuerySettings, DatabricksSettings, RedshiftSettings, SnowflakeSettings, WarehouseAuth,
    WarehouseSettings, is_warehouse_host,
};

type Parsed = Result<ParsedConnectionUrl, ParseUrlError>;

pub(crate) const BIGQUERY_HOST: &str = "bigquery.googleapis.com";

/// `None` when `input` (with any `jdbc:` prefix removed) is not a warehouse
/// address.
pub(crate) fn parse_warehouse_value(input: &str) -> Option<Parsed> {
    let (scheme, rest) = input.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    // SQLAlchemy names its driver in the scheme: `redshift+psycopg2`.
    let base = scheme.split('+').next().unwrap_or(&scheme);
    match base {
        "snowflake" => Some(snowflake(Parts::new(rest))),
        "bigquery" => Some(bigquery(rest)),
        "databricks" => Some(databricks(Parts::new(rest))),
        // Apache Spark's own JDBC scheme, which older Databricks strings use.
        "spark" => {
            let parts = Parts::new(rest);
            is_warehouse_host(DatabaseType::Databricks, &parts.host).then(|| databricks(parts))
        }
        "redshift" => Some(redshift(Parts::new(rest), false)),
        "redshift:iam" => Some(redshift(Parts::new(rest), true)),
        "postgres" | "postgresql" => {
            let parts = Parts::new(rest);
            is_warehouse_host(DatabaseType::Redshift, &parts.host).then(|| redshift(parts, false))
        }
        "https" | "http" => {
            let parts = Parts::new(rest);
            if is_warehouse_host(DatabaseType::Snowflake, &parts.host) {
                Some(snowflake(parts))
            } else if is_warehouse_host(DatabaseType::Databricks, &parts.host) {
                Some(databricks(parts))
            } else if is_warehouse_host(DatabaseType::BigQuery, &parts.host) {
                Some(Ok(bigquery_profile(BigQuerySettings::default(), None)))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn decode(text: &str) -> String {
    percent_decode_str(text).decode_utf8_lossy().into_owned()
}

/// `user:pass@host:port/a/b` followed by `?k=v&k=v` or JDBC's `;k=v;k=v`.
struct Parts {
    username: Option<String>,
    password: Option<String>,
    host: String,
    port: Option<String>,
    path: Vec<String>,
    options: Vec<(String, String)>,
}

impl Parts {
    fn new(rest: &str) -> Self {
        let (address, options) = match rest.find(['?', ';']) {
            Some(at) if rest.as_bytes()[at] == b'?' => {
                (&rest[..at], query_options(&rest[at + 1..]))
            }
            Some(at) => (&rest[..at], jdbc_options(&rest[at + 1..])),
            None => (rest, Vec::new()),
        };
        let (authority, path) = address.split_once('/').unwrap_or((address, ""));
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, authority),
        };
        let (username, password) = match userinfo {
            Some(info) => match info.split_once(':') {
                Some((user, pass)) => (Some(decode(user)), Some(decode(pass))),
                None => (Some(decode(info)), None),
            },
            None => (None, None),
        };
        let (host, port) = match hostport.split_once(':') {
            Some((host, port)) => (host, Some(port.to_string())),
            None => (hostport, None),
        };
        Self {
            username,
            password,
            host: host.trim().to_string(),
            port: port.filter(|p| !p.is_empty()),
            path: path
                .split('/')
                .filter(|s| !s.is_empty())
                .map(decode)
                .collect(),
            options,
        }
    }

    /// Remove and return the first option any of `names` spells, ignoring
    /// case. Blank values count as absent.
    fn take(&mut self, names: &[&str]) -> Option<String> {
        let at = self
            .options
            .iter()
            .position(|(key, _)| names.iter().any(|name| key.eq_ignore_ascii_case(name)))?;
        let (_, value) = self.options.remove(at);
        Some(value).filter(|v| !v.trim().is_empty())
    }

    fn port(&self) -> Result<Option<u16>, ParseUrlError> {
        self.port
            .as_deref()
            .map(|raw| match raw.parse::<u16>() {
                Ok(port) if port != 0 => Ok(port),
                _ => Err(ParseUrlError::InvalidPort(raw.to_string())),
            })
            .transpose()
    }
}

fn query_options(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (decode(key), decode(value)),
            None => (decode(pair), String::new()),
        })
        .collect()
}

/// JDBC properties are not percent-encoded.
fn jdbc_options(properties: &str) -> Vec<(String, String)> {
    properties
        .split(';')
        .filter(|pair| !pair.trim().is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key.trim().to_string(), value.trim().to_string())
        })
        .collect()
}

/// Options the profile does not model, for the status line. Values that look
/// like a credential are masked: this list is shown and logged.
fn leftovers(options: Vec<(String, String)>) -> Vec<(String, String)> {
    const SENSITIVE: [&str; 9] = [
        "password",
        "pwd",
        "secret",
        "token",
        "passphrase",
        "passcode",
        "pvtkey",
        "privatekey",
        "accesskey",
    ];
    options
        .into_iter()
        .map(|(key, value)| {
            let folded: String = key
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase();
            let sensitive = SENSITIVE.iter().any(|word| folded.contains(word));
            let value = if sensitive && !value.is_empty() {
                "<redacted>".to_string()
            } else {
                value
            };
            (key, value)
        })
        .collect()
}

fn foreign_host(engine: &str, host: &str) -> ParseUrlError {
    ParseUrlError::Url(format!("{host:?} is not a {engine} host"))
}

fn snowflake(mut parts: Parts) -> Parsed {
    let port = parts.port()?;
    // `snowflake://user@orgname-account` names the account alone. The domain
    // is appended to anything else, so the sign-in can only go to Snowflake.
    let server = if is_warehouse_host(DatabaseType::Snowflake, &parts.host) {
        parts.host.clone()
    } else {
        format!("{}.snowflakecomputing.com", parts.host)
    };
    if !is_warehouse_host(DatabaseType::Snowflake, &server) {
        return Err(foreign_host("Snowflake", &parts.host));
    }
    let username = parts.username.take().or(parts.take(&["user", "username"]));
    let secret = parts
        .password
        .take()
        .or(parts.take(&["password", "pwd"]))
        .or(parts.take(&["token"]));
    let key_path = parts.take(&["private_key_file", "privateKeyFile"]);
    let passphrase = parts.take(&["private_key_file_pwd", "privateKeyFilePwd"]);
    let authenticator = parts
        .take(&["authenticator"])
        .map(|a| a.to_ascii_lowercase());
    let path = std::mem::take(&mut parts.path);
    // Web addresses (`/console/login`) are not a database path.
    let (path_db, path_schema) = match path.first().map(String::as_str) {
        Some("console") => (None, None),
        _ => (path.first().cloned(), path.get(1).cloned()),
    };
    let settings = SnowflakeSettings {
        warehouse: parts.take(&["warehouse"]),
        role: parts.take(&["role"]),
        schema: parts.take(&["schema"]).or(path_schema),
        query_tag: parts.take(&["query_tag", "queryTag"]),
    };
    let database = parts.take(&["db", "database"]).or(path_db);
    let (auth, password) = match key_path {
        Some(key_path) => (
            Some(WarehouseAuth::SnowflakeKeyPair {
                username: username.clone().unwrap_or_default(),
                key_path: PathBuf::from(key_path),
                passphrase_ref: crate::connection::SecretRef::empty_in_memory(),
            }),
            passphrase,
        ),
        // A programmatic access token is accepted where a password goes.
        None if secret.is_some() && authenticator.as_deref() != Some("externalbrowser") => {
            (None, secret)
        }
        None => (WarehouseAuth::default_for(DatabaseType::Snowflake), None),
    };
    Ok(ParsedConnectionUrl {
        engine: DatabaseType::Snowflake,
        server,
        port,
        database,
        username,
        password,
        encrypt: Some(true),
        warehouse: Some(WarehouseSettings::Snowflake(settings)),
        warehouse_auth: auth,
        extra_options: leftovers(parts.options),
        ..Default::default()
    })
}

fn databricks(mut parts: Parts) -> Parsed {
    let port = parts.port()?;
    if !is_warehouse_host(DatabaseType::Databricks, &parts.host) {
        return Err(foreign_host("Databricks", &parts.host));
    }
    let http_path = parts.take(&["httpPath", "http_path"]);
    let path = std::mem::take(&mut parts.path);
    // `/sql/1.0/warehouses/<id>` in either place, or the workspace page
    // `/sql/warehouses/<id>`; any other path names the schema.
    let warehouse_path = http_path.map(|p| p.split('/').map(str::to_string).collect::<Vec<_>>());
    let after_warehouses = |segments: &[String]| {
        let at = segments
            .iter()
            .position(|s| matches!(s.as_str(), "warehouses" | "endpoints"))?;
        segments.get(at + 1).filter(|id| !id.is_empty()).cloned()
    };
    let from_path = after_warehouses(&path);
    let warehouse_id = warehouse_path
        .as_deref()
        .and_then(after_warehouses)
        .or(from_path.clone())
        .unwrap_or_default();
    let path_schema = match from_path {
        Some(_) => None,
        None => path.first().cloned(),
    };
    let client_id = parts.take(&["OAuth2ClientId"]);
    let client_secret = parts.take(&["OAuth2Secret"]);
    let flow = parts.take(&["Auth_Flow"]);
    let username = parts.username.take().or(parts.take(&["UID", "user"]));
    let token = parts
        .password
        .take()
        .or(parts.take(&["PWD", "password"]))
        .or(parts.take(&["Auth_AccessToken"]));
    for handled in ["AuthMech", "transportMode", "ssl"] {
        parts.take(&[handled]);
    }
    let (auth, password) = match (flow.as_deref(), client_id) {
        (Some("1"), Some(client_id)) => (
            Some(WarehouseAuth::ClientCredentials {
                client_id,
                secret_ref: crate::connection::SecretRef::empty_in_memory(),
            }),
            client_secret,
        ),
        (Some("2"), client_id) => (
            Some(WarehouseAuth::BrowserOAuth {
                client_id: client_id.unwrap_or_default(),
                redirect_port: None,
                client_secret_ref: crate::connection::SecretRef::empty_in_memory(),
                impersonate: None,
            }),
            client_secret,
        ),
        _ => (None, token),
    };
    Ok(ParsedConnectionUrl {
        engine: DatabaseType::Databricks,
        server: parts.host.clone(),
        port,
        database: parts.take(&["ConnCatalog", "catalog"]),
        // `token` is the fixed user name that goes with an access token.
        username: username.filter(|u| u != "token"),
        password,
        encrypt: Some(true),
        warehouse: Some(WarehouseSettings::Databricks(DatabricksSettings {
            warehouse_id,
            schema: parts.take(&["ConnSchema", "schema"]).or(path_schema),
            start_without_asking: false,
        })),
        warehouse_auth: auth,
        extra_options: leftovers(parts.options),
        ..Default::default()
    })
}

fn bigquery_profile(
    settings: BigQuerySettings,
    auth: Option<WarehouseAuth>,
) -> ParsedConnectionUrl {
    ParsedConnectionUrl {
        engine: DatabaseType::BigQuery,
        server: BIGQUERY_HOST.to_string(),
        database: Some(settings.billing_project.clone()).filter(|p| !p.is_empty()),
        encrypt: Some(true),
        warehouse: Some(WarehouseSettings::BigQuery(settings)),
        warehouse_auth: auth.or_else(|| WarehouseAuth::default_for(DatabaseType::BigQuery)),
        ..Default::default()
    }
}

/// `bigquery://<project>/<dataset>` (SQLAlchemy), or the JDBC form whose
/// authority is itself a URL: `bigquery://https://host:443;ProjectId=…`. The
/// host is ignored: SQLly only talks to Google's public endpoint.
fn bigquery(rest: &str) -> Parsed {
    let lower = rest.to_ascii_lowercase();
    let nested = ["https://", "http://"]
        .iter()
        .find(|scheme| lower.starts_with(*scheme))
        .map(|scheme| &rest[scheme.len()..]);
    let mut parts = Parts::new(nested.unwrap_or(rest));
    if nested.is_some() {
        let host = parts.host.to_ascii_lowercase();
        if !(host == "www.googleapis.com" || is_warehouse_host(DatabaseType::BigQuery, &host)) {
            return Err(foreign_host("BigQuery", &parts.host));
        }
    }
    let project = parts
        .take(&["ProjectId"])
        .or_else(|| (nested.is_none() && !parts.host.is_empty()).then(|| parts.host.clone()));
    let path_dataset = parts.path.first().filter(|_| nested.is_none()).cloned();
    let key_file = parts.take(&["OAuthPvtKeyPath", "credentials_path"]);
    parts.take(&["OAuthType"]);
    let list = |text: String| {
        text.split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let mut settings = BigQuerySettings {
        billing_project: project.unwrap_or_default(),
        default_dataset: parts.take(&["DefaultDataset"]).or(path_dataset),
        extra_projects: parts
            .take(&["AdditionalProjects"])
            .map(list)
            .unwrap_or_default(),
        location: parts.take(&["Location"]),
        ..Default::default()
    };
    if let Some(cap) = parts
        .take(&["MaximumBytesBilled", "maximum_bytes_billed"])
        .and_then(|text| text.parse::<u64>().ok())
        .filter(|cap| *cap > 0)
    {
        settings.maximum_bytes_billed = Some(cap);
    }
    let auth = key_file.map(|path| WarehouseAuth::GoogleServiceAccountFile {
        path: PathBuf::from(path),
        impersonate: None,
    });
    let mut parsed = bigquery_profile(settings, auth);
    parsed.extra_options = leftovers(parts.options);
    Ok(parsed)
}

fn redshift(mut parts: Parts, iam: bool) -> Parsed {
    // `jdbc:redshift:iam://cluster:region/db` leaves the host for the driver
    // to look up; SQLly needs the address itself.
    if parts.host.is_empty() || (iam && !parts.host.contains('.')) {
        return Err(ParseUrlError::Url(
            "give the full Redshift endpoint host".to_string(),
        ));
    }
    if iam && !is_warehouse_host(DatabaseType::Redshift, &parts.host) {
        return Err(foreign_host("Redshift", &parts.host));
    }
    let auth = iam.then(|| WarehouseAuth::RedshiftIam {
        profile: parts.take(&["Profile"]),
        db_user: parts.take(&["DbUser"]).unwrap_or_default(),
    });
    let region = parts.take(&["Region"]);
    let mut parsed = ParsedConnectionUrl {
        engine: DatabaseType::Redshift,
        server: parts.host.clone(),
        port: parts.port()?,
        database: parts.path.first().cloned(),
        username: parts.username.take(),
        password: parts.password.take(),
        warehouse: Some(WarehouseSettings::Redshift(RedshiftSettings {
            region,
            ..Default::default()
        })),
        warehouse_auth: auth,
        ..Default::default()
    };
    let extra = crate::connection_url::apply_option_pairs(
        &mut parsed,
        std::mem::take(&mut parts.options),
        false,
    );
    parsed.extra_options.extend(extra);
    parsed.extra_options = leftovers(std::mem::take(&mut parsed.extra_options));
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_connection_url as parse;

    #[test]
    fn snowflake_forms() {
        let p = parse(
            "jdbc:snowflake://org-acct.snowflakecomputing.com/?db=SALES&schema=RAW&warehouse=WH&role=R",
        )
        .unwrap();
        assert_eq!(p.engine, DatabaseType::Snowflake);
        assert_eq!(p.server, "org-acct.snowflakecomputing.com");
        assert_eq!(p.database.as_deref(), Some("SALES"));
        assert_eq!(
            p.warehouse,
            Some(WarehouseSettings::Snowflake(SnowflakeSettings {
                warehouse: Some("WH".into()),
                role: Some("R".into()),
                schema: Some("RAW".into()),
                query_tag: None,
            }))
        );
        assert!(matches!(
            p.warehouse_auth,
            Some(WarehouseAuth::BrowserOAuth { .. })
        ));

        let p = parse("snowflake://ann:pat%40x@org-acct/DB/S?warehouse=W").unwrap();
        assert_eq!(p.server, "org-acct.snowflakecomputing.com");
        assert_eq!(p.password.as_deref(), Some("pat@x"));
        assert_eq!(p.database.as_deref(), Some("DB"));
        assert_eq!(p.warehouse_auth, None);

        let p = parse("https://org-acct.snowflakecomputing.com/console/login").unwrap();
        assert_eq!(p.engine, DatabaseType::Snowflake);
        assert_eq!(p.database, None);

        let p = parse("snowflake://evil.test/DB").unwrap();
        assert_eq!(p.server, "evil.test.snowflakecomputing.com");
        assert!(parse("snowflake:///DB").is_err());
    }

    #[test]
    fn databricks_forms() {
        for url in [
            "jdbc:databricks://adb-1.2.azuredatabricks.net:443/default;transportMode=http;ssl=1;AuthMech=3;httpPath=/sql/1.0/warehouses/abc123;UID=token;PWD=dapiX",
            "jdbc:spark://adb-1.2.azuredatabricks.net:443/default;AuthMech=3;httpPath=/sql/1.0/warehouses/abc123;UID=token;PWD=dapiX",
            "databricks://token:dapiX@adb-1.2.azuredatabricks.net:443/default?http_path=/sql/1.0/warehouses/abc123",
        ] {
            let p = parse(url).unwrap();
            assert_eq!(p.engine, DatabaseType::Databricks, "{url}");
            assert_eq!(p.server, "adb-1.2.azuredatabricks.net");
            assert_eq!(p.port, Some(443));
            assert_eq!(p.username, None);
            assert_eq!(p.password.as_deref(), Some("dapiX"));
            assert_eq!(p.extra_options, vec![]);
            let Some(WarehouseSettings::Databricks(settings)) = p.warehouse else {
                panic!("{url}");
            };
            assert_eq!(settings.warehouse_id, "abc123");
            assert_eq!(settings.schema.as_deref(), Some("default"));
            assert!(!settings.start_without_asking);
        }
        let p = parse("https://dbc-1.cloud.databricks.com/sql/warehouses/ff00?o=1").unwrap();
        let Some(WarehouseSettings::Databricks(settings)) = p.warehouse else {
            panic!();
        };
        assert_eq!(settings.warehouse_id, "ff00");
        assert_eq!(settings.schema, None);
        let p = parse(
            "jdbc:databricks://dbc-1.cloud.databricks.com:443;AuthMech=11;Auth_Flow=1;OAuth2ClientId=app;OAuth2Secret=hush;httpPath=/sql/1.0/warehouses/a",
        )
        .unwrap();
        assert_eq!(p.password.as_deref(), Some("hush"));
        assert!(!format!("{p:?}").contains("hush"));
        assert!(matches!(
            p.warehouse_auth,
            Some(WarehouseAuth::ClientCredentials { .. })
        ));
    }

    #[test]
    fn bigquery_forms() {
        let p = parse(
            "jdbc:bigquery://https://www.googleapis.com/bigquery/v2:443;ProjectId=pay;OAuthType=0;OAuthPvtKeyPath=/k.json;OAuthClientSecret=hush;Location=EU",
        )
        .unwrap();
        assert_eq!(p.engine, DatabaseType::BigQuery);
        assert_eq!(p.server, BIGQUERY_HOST);
        assert_eq!(p.database.as_deref(), Some("pay"));
        assert!(!format!("{p:?}").contains("hush"));
        assert!(matches!(
            p.warehouse_auth,
            Some(WarehouseAuth::GoogleServiceAccountFile { .. })
        ));
        let Some(WarehouseSettings::BigQuery(settings)) = p.warehouse else {
            panic!();
        };
        assert_eq!(settings.location.as_deref(), Some("EU"));
        assert_eq!(
            settings.maximum_bytes_billed,
            Some(crate::warehouse::DEFAULT_MAXIMUM_BYTES_BILLED)
        );
        let p = parse("bigquery://my-proj/sales").unwrap();
        let Some(WarehouseSettings::BigQuery(settings)) = p.warehouse else {
            panic!();
        };
        assert_eq!(settings.billing_project, "my-proj");
        assert_eq!(settings.default_dataset.as_deref(), Some("sales"));
        assert!(parse("jdbc:bigquery://https://evil.test:443;ProjectId=p").is_err());
    }

    #[test]
    fn redshift_forms() {
        let host = "c.abc.us-east-1.redshift.amazonaws.com";
        for url in [
            format!("jdbc:redshift://{host}:5439/dev?user=u&password=p&sslmode=verify-full"),
            format!("redshift+psycopg2://u:p@{host}:5439/dev?sslmode=verify-full"),
            format!("postgres://u:p@{host}:5439/dev?sslmode=verify-full"),
        ] {
            let p = parse(&url).unwrap();
            assert_eq!(p.engine, DatabaseType::Redshift, "{url}");
            assert_eq!(p.server, host);
            assert_eq!(p.port, Some(5439));
            assert_eq!(p.database.as_deref(), Some("dev"));
            assert_eq!(p.username.as_deref(), Some("u"));
            assert_eq!(p.password.as_deref(), Some("p"));
            assert_eq!(p.tls_mode, Some(crate::TlsMode::VerifyFull));
            assert_eq!(p.warehouse_auth, None);
        }
        let p = parse(&format!(
            "jdbc:redshift:iam://{host}:5439/dev;DbUser=ann;Profile=work;SecretAccessKey=hush"
        ))
        .unwrap();
        assert_eq!(
            p.warehouse_auth,
            Some(WarehouseAuth::RedshiftIam {
                profile: Some("work".into()),
                db_user: "ann".into(),
            })
        );
        assert!(!format!("{p:?}").contains("hush"));
        assert!(parse("jdbc:redshift:iam://cluster:us-east-1/dev").is_err());
        assert!(parse("jdbc:redshift:iam://evil.test:5439/dev").is_err());
    }

    #[test]
    fn look_alike_hosts_keep_their_old_meaning() {
        for url in [
            "https://snowflakecomputing.com.evil.test/",
            "https://evil.test/a.snowflakecomputing.com",
            "https://a.snowflakecomputing.com@evil.test/",
            "https://bigquery.googleapis.com.evil.test/",
        ] {
            assert_eq!(parse(url).unwrap().engine, DatabaseType::LibSql, "{url}");
        }
        assert_eq!(
            parse("postgres://u@redshift.amazonaws.com.evil.test/db")
                .unwrap()
                .engine,
            DatabaseType::Postgres
        );
        assert!(parse("databricks://evil.test/default").is_err());
        assert!(parse("spark://evil.test/default").is_err());
    }
}
