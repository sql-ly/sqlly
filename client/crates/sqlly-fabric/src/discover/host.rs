//! What a host name or connection string says before anything connects:
//! which kind of endpoint it is, whether it is a private link address, and
//! which settings Fabric does not take.
//!
//! - Warehouses, SQL analytics endpoints and warehouse snapshots:
//!   <https://learn.microsoft.com/en-us/fabric/data-warehouse/connectivity>
//! - SQL database in Fabric:
//!   <https://learn.microsoft.com/en-us/fabric/database/sql/connect>
//! - Workspace private links:
//!   <https://learn.microsoft.com/en-us/fabric/security/security-workspace-level-private-links-overview>

use crate::endpoint::FABRIC_SQL_PORT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostKind {
    /// A warehouse, a SQL analytics endpoint or a warehouse snapshot. The
    /// host is the same for all three; the database name decides.
    Warehouse,
    /// SQL database in Fabric.
    SqlDatabase,
    /// Azure SQL Database, outside Fabric.
    AzureSql,
    Kusto,
    OneLake,
    FabricApi,
    /// Not a Microsoft Fabric or Azure SQL address SQLLY knows.
    Other,
}

impl HostKind {
    pub fn as_str(self) -> &'static str {
        match self {
            HostKind::Warehouse => "warehouse",
            HostKind::SqlDatabase => "sql_database",
            HostKind::AzureSql => "azure_sql",
            HostKind::Kusto => "kusto",
            HostKind::OneLake => "onelake",
            HostKind::FabricApi => "fabric_api",
            HostKind::Other => "other",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostInfo {
    pub host: String,
    pub kind: HostKind,
    /// The address carries a workspace zone (`z` and two hex digits), so it
    /// reaches one workspace and works over that workspace's private link.
    pub private_link: bool,
}

pub fn classify_host(host: &str) -> HostInfo {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let is = |suffix: &str| host.strip_suffix(suffix).is_some_and(|p| !p.is_empty());
    let kind = if is(".datawarehouse.fabric.microsoft.com")
        || is(".sql.fabric.microsoft.com")
        || is(".datawarehouse.pbidedicated.windows.net")
    {
        HostKind::Warehouse
    } else if is(".database.fabric.microsoft.com") {
        HostKind::SqlDatabase
    } else if is(".database.windows.net") {
        HostKind::AzureSql
    } else if is(".kusto.fabric.microsoft.com") || is(".kusto.windows.net") {
        HostKind::Kusto
    } else if is(".dfs.fabric.microsoft.com")
        || is(".blob.fabric.microsoft.com")
        || is(".onelake.fabric.microsoft.com")
        || host == "onelake.table.fabric.microsoft.com"
    {
        HostKind::OneLake
    } else if host == "api.fabric.microsoft.com" || is(".api.fabric.microsoft.com") {
        HostKind::FabricApi
    } else {
        HostKind::Other
    };
    let private_link = host.ends_with(".fabric.microsoft.com") && host.split('.').any(is_zone);
    HostInfo {
        host,
        kind,
        private_link,
    }
}

/// `z` and the first two characters of the workspace ID.
fn is_zone(label: &str) -> bool {
    label.len() == 3 && label.starts_with('z') && label[1..].chars().all(|c| c.is_ascii_hexdigit())
}

/// The workspace ID without dashes and its zone label.
fn zone(workspace_id: &str) -> Option<(String, String)> {
    let id: String = workspace_id
        .chars()
        .filter(|c| *c != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    (id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit())).then(|| {
        let z = format!("z{}", &id[..2]);
        (id, z)
    })
}

/// The private link form of a warehouse host: the zone goes after the first
/// label. `None` when `host` is not a public warehouse host.
pub fn private_warehouse_host(host: &str, workspace_id: &str) -> Option<String> {
    let info = classify_host(host);
    if info.kind != HostKind::Warehouse
        || info.private_link
        || !info.host.ends_with(".datawarehouse.fabric.microsoft.com")
    {
        return None;
    }
    let (first, rest) = info.host.split_once('.')?;
    let (_, z) = zone(workspace_id)?;
    Some(format!("{first}.{z}.{rest}"))
}

/// The workspace's own REST address, for a network that only allows its
/// private link.
pub fn private_api_host(workspace_id: &str) -> Option<String> {
    let (id, z) = zone(workspace_id)?;
    Some(format!("{id}.{z}.w.api.fabric.microsoft.com"))
}

/// The workspace's own OneLake (ADLS) address.
pub fn private_onelake_host(workspace_id: &str) -> Option<String> {
    let (id, z) = zone(workspace_id)?;
    Some(format!("{id}.{z}.dfs.fabric.microsoft.com"))
}

/// An ADO.NET connection string for other tools, with browser sign-in and no
/// secret.
pub fn ado_net_string(host: &str, port: u16, database: &str) -> String {
    let database = if database.contains([';', '=', '"', '\'']) || database.trim() != database {
        format!("\"{}\"", database.replace('"', "\"\""))
    } else {
        database.to_string()
    };
    format!(
        "Server=tcp:{host},{port};Initial Catalog={database};Encrypt=True;Authentication=Active Directory Interactive"
    )
}

/// Something about a connection string worth saying.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StringNote {
    /// `MultipleActiveResultSets` was removed: Fabric SQL does not support it.
    MarsRemoved,
    /// A password or token was removed from the cleaned text.
    SecretRemoved,
    /// No Initial Catalog: a Fabric host then opens `master`.
    NoCatalog,
    /// A SQL user name and password: Fabric SQL takes Entra sign-in only.
    SqlLogin,
    NotEncrypted,
    TrustsAnyCertificate,
    /// Fabric SQL answers on port 1433.
    OtherPort(u16),
    NoHost,
    NotFabric,
}

impl StringNote {
    pub fn key(&self) -> &'static str {
        match self {
            StringNote::MarsRemoved => "mars_removed",
            StringNote::SecretRemoved => "secret_removed",
            StringNote::NoCatalog => "no_catalog",
            StringNote::SqlLogin => "sql_login",
            StringNote::NotEncrypted => "not_encrypted",
            StringNote::TrustsAnyCertificate => "trusts_certificate",
            StringNote::OtherPort(_) => "other_port",
            StringNote::NoHost => "no_host",
            StringNote::NotFabric => "not_fabric",
        }
    }

    /// English text for the command line and MCP; the app has its own
    /// translations under the same keys.
    pub fn text(&self) -> String {
        match self {
            StringNote::MarsRemoved => "MultipleActiveResultSets was removed. Fabric SQL endpoints do not support it.".into(),
            StringNote::SecretRemoved => "The password or token was removed from the cleaned text.".into(),
            StringNote::NoCatalog => "There is no Initial Catalog. Without one the connection opens master, not your item. Add the item's name.".into(),
            StringNote::SqlLogin => "It uses a SQL user name and password. Fabric SQL accepts Microsoft Entra sign-in only.".into(),
            StringNote::NotEncrypted => "Encryption is turned off. Fabric only accepts encrypted connections.".into(),
            StringNote::TrustsAnyCertificate => "It accepts any server certificate. Fabric's certificates are publicly trusted, so remove TrustServerCertificate.".into(),
            StringNote::OtherPort(p) => format!("It uses port {p}. Fabric SQL endpoints answer on port 1433."),
            StringNote::NoHost => "No server name was found.".into(),
            StringNote::NotFabric => "The server is not a Fabric address SQLLY knows, so only general checks were made.".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedString {
    pub host: Option<HostInfo>,
    pub database: Option<String>,
    /// The connection string without unsupported settings and secrets.
    pub cleaned: String,
    pub notes: Vec<StringNote>,
}

/// `key=value` parts of an ADO.NET style string; a `;` inside quotes does
/// not split, nor one inside the braces ODBC puts around a value.
fn split_parts(input: &str) -> Vec<(String, String)> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().chain(std::iter::once(';')).peekable();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('{', None) if current.trim_end().ends_with('=') => quote = Some('}'),
            // `}}` is a brace in the value.
            ('}', Some('}')) if chars.peek() == Some(&'}') => {
                chars.next();
                current.push(c);
            }
            (';', None) => {
                if let Some((k, v)) = current.split_once('=') {
                    parts.push((k.trim().to_string(), v.trim().to_string()));
                }
                current.clear();
                continue;
            }
            ('"' | '\'', None) => quote = Some(c),
            (q, Some(open)) if q == open => quote = None,
            _ => {}
        }
        current.push(c);
    }
    // An unclosed quote: keep nothing of it, it may hold a secret.
    parts
}

fn unquote(v: &str) -> &str {
    ['"', '\'']
        .iter()
        .find_map(|q| v.strip_prefix(*q)?.strip_suffix(*q))
        .or_else(|| v.strip_prefix('{')?.strip_suffix('}'))
        .unwrap_or(v)
}

fn normalized_key(key: &str) -> String {
    key.chars()
        .filter(|c| !c.is_whitespace() && *c != '_')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// True for text that should go through [`check_string`]: it names a server,
/// or is a bare host name.
pub fn looks_like_connection_string(input: &str) -> bool {
    let input = input.trim();
    let names_server = split_parts(input)
        .iter()
        .any(|(k, _)| is_server_key(&normalized_key(k)));
    names_server
        || (!input.is_empty()
            && !input.contains(char::is_whitespace)
            && classify_host(host_and_port(input).0).kind != HostKind::Other)
}

/// Any key that says it holds a secret, in the spelling of any driver:
/// `ClientSecret`, `trustStorePassword`, `AccessToken`, `Application Key`.
/// A key that only names one, such as `SharedAccessKeyName`, is kept.
fn is_secret_key(k: &str) -> bool {
    ["password", "pwd", "passphrase", "secret", "token"]
        .iter()
        .any(|word| k.contains(word))
        || [
            "applicationkey",
            "appkey",
            "accountkey",
            "sharedaccesskey",
            "sharedaccesssignature",
        ]
        .iter()
        .any(|word| k.ends_with(word))
}

/// `scheme://user:password@host` without the user and password. `None` when
/// the text has none.
fn without_user_info(input: &str) -> Option<String> {
    let (scheme, rest) = input.split_once("://")?;
    let end = rest.find(';').unwrap_or(rest.len());
    let at = rest[..end].rfind('@')?;
    Some(format!("{scheme}://{}", &rest[at + 1..]))
}

fn is_server_key(k: &str) -> bool {
    matches!(
        k,
        "server" | "datasource" | "address" | "addr" | "networkaddress"
    )
}

/// `tcp:host\instance,port` or `https://host/…` as host and port.
fn host_and_port(raw: &str) -> (&str, Option<u16>) {
    let raw = raw.trim();
    let raw = match raw.get(..4) {
        Some(p) if p.eq_ignore_ascii_case("tcp:") => &raw[4..],
        _ => raw,
    };
    let raw = raw.strip_prefix("https://").unwrap_or(raw);
    let raw = raw.split('/').next().unwrap_or(raw);
    let (host, port) = match raw.split_once([',', ':']) {
        Some((h, p)) => (h, p.trim().parse().ok()),
        None => (raw, None),
    };
    (host.split('\\').next().unwrap_or(host).trim(), port)
}

/// Reads a connection string or bare host, and returns it without the
/// settings Fabric does not take. Never returns a password.
pub fn check_string(input: &str) -> CheckedString {
    let without_user = without_user_info(input.trim());
    let input = without_user.as_deref().unwrap_or(input.trim());
    let mut notes = Vec::new();
    let mut add = |n: StringNote| {
        if !notes.contains(&n) {
            notes.push(n);
        }
    };
    if without_user.is_some() {
        add(StringNote::SecretRemoved);
    }
    if !input.contains('=') {
        let (host, port) = host_and_port(input);
        let info = (!host.is_empty()).then(|| classify_host(host));
        match &info {
            None => add(StringNote::NoHost),
            Some(i) if i.kind == HostKind::Other => add(StringNote::NotFabric),
            Some(i) if matches!(i.kind, HostKind::Warehouse | HostKind::SqlDatabase) => {
                add(StringNote::NoCatalog);
                if let Some(p) = port.filter(|p| *p != FABRIC_SQL_PORT) {
                    add(StringNote::OtherPort(p));
                }
            }
            Some(_) => {}
        }
        return CheckedString {
            host: info,
            database: None,
            cleaned: input.to_string(),
            notes,
        };
    }

    let mut host = None;
    let mut port = None;
    let mut database = None;
    let mut sql_user = false;
    let mut entra = false;
    let mut kept = Vec::new();
    for (key, value) in split_parts(input) {
        let k = normalized_key(&key);
        let plain = unquote(&value);
        let on = matches!(plain.to_ascii_lowercase().as_str(), "true" | "yes" | "1");
        let off = matches!(
            plain.to_ascii_lowercase().as_str(),
            "false" | "no" | "0" | "optional"
        );
        match k.as_str() {
            _ if is_server_key(&k) => {
                let (h, p) = host_and_port(plain);
                host = (!h.is_empty()).then(|| classify_host(h));
                port = p;
            }
            "initialcatalog" | "database" => {
                database = (!plain.is_empty()).then(|| plain.to_string());
            }
            "multipleactiveresultsets" | "marsconnection" => {
                if on {
                    add(StringNote::MarsRemoved);
                }
                continue;
            }
            _ if is_secret_key(&k) => {
                add(StringNote::SecretRemoved);
                continue;
            }
            "userid" | "uid" | "user" => sql_user = true,
            "authentication" => {
                entra = plain.to_ascii_lowercase().contains("activedirectory")
                    || plain.to_ascii_lowercase().contains("active directory")
            }
            "encrypt" if off => add(StringNote::NotEncrypted),
            "trustservercertificate" if on => add(StringNote::TrustsAnyCertificate),
            _ => {}
        }
        kept.push(format!("{key}={value}"));
    }
    let fabric_sql = host
        .as_ref()
        .is_some_and(|h: &HostInfo| matches!(h.kind, HostKind::Warehouse | HostKind::SqlDatabase));
    match &host {
        None => add(StringNote::NoHost),
        Some(h) if h.kind == HostKind::Other => add(StringNote::NotFabric),
        _ => {}
    }
    if fabric_sql {
        if database.is_none() {
            add(StringNote::NoCatalog);
        }
        if sql_user && !entra {
            add(StringNote::SqlLogin);
        }
        if let Some(p) = port.filter(|p| *p != FABRIC_SQL_PORT) {
            add(StringNote::OtherPort(p));
        }
    } else {
        // These settings are only wrong for Fabric.
        notes.retain(|n| {
            !matches!(
                n,
                StringNote::NotEncrypted | StringNote::TrustsAnyCertificate
            )
        });
    }
    CheckedString {
        host,
        database,
        cleaned: kept.join(";"),
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: &str = "cfafbeb1-8037-4d0c-896e-a46fb27ff227";

    #[test]
    fn hosts_are_told_apart_by_suffix() {
        let kind = |h: &str| classify_host(h).kind;
        assert_eq!(
            kind("ABC-def.datawarehouse.fabric.microsoft.com"),
            HostKind::Warehouse
        );
        assert_eq!(
            kind("abc.datawarehouse.pbidedicated.windows.net"),
            HostKind::Warehouse
        );
        assert_eq!(
            kind("srv.database.fabric.microsoft.com"),
            HostKind::SqlDatabase
        );
        assert_eq!(kind("srv.database.windows.net"), HostKind::AzureSql);
        assert_eq!(kind("trd-x.z0.kusto.fabric.microsoft.com"), HostKind::Kusto);
        assert_eq!(kind("onelake.dfs.fabric.microsoft.com"), HostKind::OneLake);
        assert_eq!(
            kind("x.datawarehouse.fabric.microsoft.com.evil.example"),
            HostKind::Other
        );
        assert!(!classify_host("trd-x.z0.kusto.fabric.microsoft.com").private_link);
    }

    #[test]
    fn private_link_hosts_follow_the_documented_form() {
        let public = "abc-def.datawarehouse.fabric.microsoft.com";
        let private = private_warehouse_host(public, WS).unwrap();
        assert_eq!(private, "abc-def.zcf.datawarehouse.fabric.microsoft.com");
        assert!(classify_host(&private).private_link);
        assert_eq!(private_warehouse_host(&private, WS), None);
        assert_eq!(
            private_warehouse_host("srv.database.fabric.microsoft.com", WS),
            None
        );
        // The sample response of Get Workspace on Microsoft Learn.
        assert_eq!(
            private_api_host(WS).unwrap(),
            "cfafbeb180374d0c896ea46fb27ff227.zcf.w.api.fabric.microsoft.com"
        );
        assert_eq!(
            private_onelake_host(WS).unwrap(),
            "cfafbeb180374d0c896ea46fb27ff227.zcf.dfs.fabric.microsoft.com"
        );
        assert_eq!(private_api_host("not-a-guid"), None);
    }

    #[test]
    fn unsupported_settings_and_secrets_leave_the_string() {
        let c = check_string(
            "Data Source=tcp:abc.datawarehouse.fabric.microsoft.com,1433;User ID=sa;Password=\"p;w\";MultipleActiveResultSets=True;Encrypt=False",
        );
        assert_eq!(c.host.unwrap().kind, HostKind::Warehouse);
        assert_eq!(
            c.cleaned,
            "Data Source=tcp:abc.datawarehouse.fabric.microsoft.com,1433;User ID=sa;Encrypt=False"
        );
        assert_eq!(
            c.notes,
            [
                StringNote::SecretRemoved,
                StringNote::MarsRemoved,
                StringNote::NotEncrypted,
                StringNote::NoCatalog,
                StringNote::SqlLogin,
            ]
        );
    }

    #[test]
    fn a_good_string_has_nothing_to_say() {
        let c = check_string(
            "Server=abc.datawarehouse.fabric.microsoft.com;Initial Catalog=Sales;Authentication=Active Directory Interactive;User ID=a@b.example;MultipleActiveResultSets=False;Encrypt=Strict",
        );
        assert_eq!(c.notes, []);
        assert_eq!(c.database.as_deref(), Some("Sales"));
        assert!(!c.cleaned.contains("MultipleActive"));
    }

    #[test]
    fn a_copied_string_passes_its_own_check() {
        let text = ado_net_string(
            "abc.datawarehouse.fabric.microsoft.com",
            1433,
            "Sales; \"EU\"",
        );
        assert!(text.contains(r#"Initial Catalog="Sales; ""EU""";"#));
        assert_eq!(check_string(&text).notes, []);
    }

    #[test]
    fn an_unclosed_quote_never_shows_what_it_held() {
        let c = check_string("Server=h.example;Password=\"secret;Encrypt=True");
        assert!(!c.cleaned.contains("secret"));
    }

    #[test]
    fn no_drivers_way_of_writing_a_secret_gets_through() {
        for text in [
            "Server=h.example;ClientSecret=hunter2",
            "Server=h.example;trustStorePassword=hunter2",
            "Server=h.example;Pwd={a;x=hunter2};Database=d",
            "Server=h.example;Pwd={a}};x=hunter2};Database=d",
            "Data Source=h.example;Application Client Id=a;Application Key=hunter2",
            "Data Source=h.example;AppKey=hunter2",
            concat!(
                "AccountName=a;AccountKey",
                "=hunter2==;EndpointSuffix=core.windows.net"
            ),
            "Endpoint=sb://h.example/;SharedAccessKeyName=n;SharedAccessKey=hunter2=",
            "BlobEndpoint=https://h.example;Shared_Access_Signature=sv=1&sig=hunter2",
            "https://sa:hunter2@h.example",
            "postgres://sa:hunter2@h.example/db?sslmode=require",
        ] {
            let c = check_string(text);
            assert!(!c.cleaned.contains("hunter2"), "{}", c.cleaned);
            assert!(c.notes.contains(&StringNote::SecretRemoved), "{text}");
        }
        let c = check_string("Server=h.example;Pwd={a;b};Database={Sales}");
        assert_eq!(c.database.as_deref(), Some("Sales"));
    }

    #[test]
    fn keys_that_only_sound_secret_are_kept() {
        let text = "Server=h.example;SharedAccessKeyName=reader;Key Vault Name=kv;Primary Key=id";
        let c = check_string(text);
        assert_eq!(c.cleaned, text);
        assert!(!c.notes.contains(&StringNote::SecretRemoved));
    }

    #[test]
    fn bare_hosts_and_errors_are_told_apart() {
        assert!(looks_like_connection_string(
            "abc.datawarehouse.fabric.microsoft.com"
        ));
        assert!(looks_like_connection_string("Server=x;Database=y"));
        assert!(!looks_like_connection_string(
            "Login failed for user 'x'. Error=18456"
        ));
        assert_eq!(
            check_string("abc.datawarehouse.fabric.microsoft.com").notes,
            [StringNote::NoCatalog]
        );
    }
}
