//! Profile → Oracle connect parameters, plus the one error every Oracle user
//! hits first: the Instant Client library is not installed.

use sqlly_core::oracle_tns::{
    descriptor_names_wallet, descriptor_uses_tcps, descriptor_value, expand_directory,
    with_security,
};
use sqlly_core::{
    AuthenticationType, ConnectionProfile, DisplayMessage, OracleConnectionOptions,
    OracleSessionRole, StudioError, StudioResult, resolve_tns_alias,
};
use std::path::{Path, PathBuf};

/// Prefix in the Database field that selects a SID instead of a service
/// name (`SID:ORCL`). Case-insensitive.
pub const SID_PREFIX: &str = "SID:";

/// Environment variable naming the folder that holds the Instant Client
/// shared library, for machines where it cannot go on the default search
/// path. Read once, before the first connection.
pub const CLIENT_DIR_ENV: &str = "SQLLY_ORACLE_CLIENT_DIR";

/// Administrative session role parsed off the username (`sys AS SYSDBA`) or
/// configured in `profile.oracle_options.session_role`.
pub type SessionRole = OracleSessionRole;

/// Everything the driver needs to dial: the username with any `AS SYSDBA`
/// suffix or `[proxy]` bracket stripped, the role, enterprise options, and
/// the connect string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectParams {
    pub username: String,
    pub role: SessionRole,
    pub connect_string: String,
    pub proxy_user: Option<String>,
    pub edition: Option<String>,
    pub external_auth: bool,
    pub call_timeout_ms: Option<u32>,
    pub client_identifier: Option<String>,
    pub module: Option<String>,
    pub action: Option<String>,
}

/// The connect string for a profile.
///
/// - A Server value that starts with `(` is a full connect descriptor.
/// - A Server value containing `/` is already an EZConnect string
///   (`host:1521/service`).
/// - Otherwise the Database field supplies the service name
///   (`//host:port/service`), or with the `SID:` prefix a SID, rendered as a
///   descriptor because EZConnect has no SID form.
/// - With no Database at all the Server value is a `tnsnames.ora` alias.
///
/// Without Oracle options the first, second and last shapes are passed
/// through verbatim. Oracle Client reads `TNS_ADMIN` and `sqlnet.ora` once per
/// process, so a connection's own `TNS_ADMIN` folder and wallet cannot be
/// handed to it as such: the alias is looked up here, and the wallet and the
/// server name check travel in the descriptor's `SECURITY` section.
pub fn connect_string(profile: &ConnectionProfile) -> StudioResult<String> {
    connect_string_at(profile, None)
}

/// Whether the profile dials a plain `host` + `port` + service/SID (the
/// only shape a tunnel can rewrite). Connect descriptors, EZConnect strings
/// and `tnsnames.ora` aliases carry their own address and pass through.
pub fn uses_plain_endpoint(profile: &ConnectionProfile) -> bool {
    let server = profile.server.trim();
    !(server.starts_with('(') || server.contains('/'))
        && profile
            .database
            .as_deref()
            .map(str::trim)
            .is_some_and(|d| !d.is_empty())
}

fn set_text(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// [`connect_string`] with the host and port replaced by `endpoint` when the
/// profile dials a plain endpoint — how an SSH tunnel, proxy hop or
/// Kubernetes port-forward reroutes the session through its local listener.
/// Descriptors, EZConnect strings and aliases ignore the override.
pub fn connect_string_at(
    profile: &ConnectionProfile,
    endpoint: Option<(&str, u16)>,
) -> StudioResult<String> {
    let server = profile.server.trim();
    let default = OracleConnectionOptions::default();
    let opts = profile.oracle_options.as_ref().unwrap_or(&default);
    let tns_admin = set_text(&opts.tns_admin).map(expand_directory);
    let wallet = set_text(&opts.wallet_dir).map(expand_directory);
    let dn_match = opts.ssl_server_dn_match;

    if server.starts_with('(') {
        return secured(server, wallet, tns_admin.as_deref(), dn_match);
    }
    if server.contains('/') {
        if !opts.use_tcps && wallet.is_none() && !dn_match {
            return Ok(server.to_string());
        }
        let Some((host, port, service)) = split_ezconnect(server) else {
            return Err(StudioError::InvalidProfileMessage(DisplayMessage::new(
                "services.oracle.ezconnect_options",
                format!(
                    "The TLS and wallet settings cannot be added to \"{server}\". Enter the host, port and service in their own fields, or put the settings in the connect string."
                )).with_arg("server", server)));
        };
        return host_descriptor(opts, (host, port), service, wallet, tns_admin.as_deref());
    }
    let Some(database) = set_text(&profile.database) else {
        if tns_admin.is_none() && wallet.is_none() && !dn_match {
            return Ok(server.to_string());
        }
        let Some(entry) = resolve_tns_alias(server, tns_admin.as_deref()) else {
            return Err(match &tns_admin {
                Some(folder) => {
                    let folder = folder.display().to_string();
                    StudioError::InvalidProfileMessage(DisplayMessage::new(
                        "services.oracle.alias_not_found_in_folder",
                        format!("The alias \"{server}\" is not in the tnsnames.ora in {folder}.")).with_arg("alias", server).with_arg("folder", folder.clone()))
                }
                None => StudioError::InvalidProfileMessage(DisplayMessage::new(
                    "services.oracle.alias_not_found",
                    format!(
                        "No tnsnames.ora with the alias \"{server}\" was found. Set the TNS_ADMIN folder of this connection."
                    )).with_arg("alias", server)),
            });
        };
        return secured(&entry.descriptor, wallet, tns_admin.as_deref(), dn_match);
    };
    // A tunnel answers on this machine's address, which no server certificate
    // names.
    if endpoint.is_some() && opts.use_tcps && dn_match {
        return Err(StudioError::InvalidProfileMessage(DisplayMessage::new(
            "services.oracle.name_check_through_tunnel",
            "The server name check cannot pass through a tunnel or proxy, because the connection goes to a local address. Turn the check off or connect directly.",
        )));
    }
    let (server, port) = endpoint.unwrap_or((server, profile.port));
    let port = if port == 0 { 1521 } else { port };
    if opts.use_tcps || wallet.is_some() {
        return host_descriptor(opts, (server, port), database, wallet, tns_admin.as_deref());
    }
    if let Some(sid) = strip_sid_prefix(database) {
        check_service(sid, "")?;
        return Ok(format!(
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST={server})(PORT={port}))(CONNECT_DATA=(SID={sid})))"
        ));
    }
    // Easy Connect takes a server mode and an instance behind the service.
    check_service(database, ":/")?;
    Ok(format!("//{server}:{port}/{database}"))
}

/// Oracle reads brackets, `?` and the like in a connect string as parts of
/// the address, so a service name or SID may not have them. The name can come
/// from outside the connection, such as a notebook or an agent.
fn check_service(name: &str, also: &str) -> StudioResult<()> {
    let fine = |c: char| c.is_alphanumeric() || "_$#.-".contains(c) || also.contains(c);
    if name.chars().all(fine) {
        return Ok(());
    }
    Err(StudioError::InvalidProfileMessage(DisplayMessage::new(
        "services.oracle.service_name_invalid",
        format!(
            "\"{name}\" is not a valid Oracle service name or SID. Use only letters, digits and _ $ # . - or enter a full connect string as the server."
        )).with_arg("database", name)))
}

/// A descriptor for a host and port with the TLS and wallet options applied.
fn host_descriptor(
    opts: &OracleConnectionOptions,
    (host, port): (&str, u16),
    database: &str,
    wallet: Option<PathBuf>,
    tns_admin: Option<&Path>,
) -> StudioResult<String> {
    let protocol = if opts.use_tcps { "TCPS" } else { "TCP" };
    let sid = strip_sid_prefix(database);
    check_service(sid.unwrap_or(database), "")?;
    let connect_data = match sid {
        Some(sid) => format!("(SID={sid})"),
        None => format!("(SERVICE_NAME={database})"),
    };
    // Said out loud: Oracle Client versions differ in what they do when the
    // descriptor leaves the name check out.
    let security = if opts.use_tcps && !opts.ssl_server_dn_match {
        "(SECURITY=(SSL_SERVER_DN_MATCH=no))"
    } else {
        ""
    };
    let descriptor = format!(
        "(DESCRIPTION=(ADDRESS=(PROTOCOL={protocol})(HOST={host})(PORT={port}))(CONNECT_DATA={connect_data}){security})"
    );
    secured(&descriptor, wallet, tns_admin, opts.ssl_server_dn_match)
}

/// Add the wallet and the server name check to a descriptor. A TCPS
/// descriptor that names no wallet uses the auto-login wallet in the
/// connection's `TNS_ADMIN` folder when there is one: an Autonomous Database
/// download holds both.
fn secured(
    descriptor: &str,
    wallet: Option<PathBuf>,
    tns_admin: Option<&Path>,
    dn_match: bool,
) -> StudioResult<String> {
    let wallet = wallet.or_else(|| {
        let folder = tns_admin?;
        (descriptor_uses_tcps(descriptor)
            && !descriptor_names_wallet(descriptor)
            && folder.join("cwallet.sso").is_file())
        .then(|| folder.to_path_buf())
    });
    let wallet =
        match wallet {
            None => None,
            Some(folder) => {
                let folder = folder.to_string_lossy();
                Some(descriptor_value(&folder).ok_or_else(|| {
                    StudioError::InvalidProfileMessage(DisplayMessage::new(
                    "services.oracle.wallet_folder_invalid",
                    format!(
                        "The wallet folder \"{folder}\" has a character Oracle does not accept."
                    )).with_arg("folder", folder.clone()))
                })?)
            }
        };
    Ok(with_security(descriptor, wallet.as_deref(), dn_match))
}

/// `[//]host[:port]/service` taken apart. `None` for the longer Easy Connect
/// Plus shapes (a protocol, several hosts, parameters, a server mode).
fn split_ezconnect(text: &str) -> Option<(&str, u16, &str)> {
    let text = text.strip_prefix("//").unwrap_or(text);
    let (address, service) = text.split_once('/')?;
    if service.is_empty() || service.contains(['/', ':', '?']) || address.contains([',', ';']) {
        return None;
    }
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) if !address.ends_with(']') => (host, port.parse().ok()?),
        _ => (address, 1521),
    };
    (!host.is_empty()).then_some((host, port, service))
}

/// `SID:ORCL` → `Some("ORCL")`; anything else → `None`.
pub fn strip_sid_prefix(database: &str) -> Option<&str> {
    let trimmed = database.trim();
    if trimmed
        .get(..SID_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SID_PREFIX))
    {
        let sid = trimmed[SID_PREFIX.len()..].trim();
        (!sid.is_empty()).then_some(sid)
    } else {
        None
    }
}

/// Split `scott AS SYSDBA` (or `SYSOPER`, `SYSBACKUP`, `SYSDG`, `SYSKM`,
/// `SYSRAC`) into the login name and the requested role.
pub fn parse_username(raw: &str) -> (String, SessionRole) {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    for (suffix, role) in [
        (" as sysdba", SessionRole::Sysdba),
        (" as sysoper", SessionRole::Sysoper),
        (" as sysbackup", SessionRole::Sysbackup),
        (" as sysdg", SessionRole::Sysdg),
        (" as syskm", SessionRole::Syskm),
        (" as sysrac", SessionRole::Sysrac),
    ] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            let name = trimmed[..stripped.len()].trim_end();
            return (name.to_string(), role);
        }
    }
    (trimmed.to_string(), SessionRole::Normal)
}

/// Split Oracle proxy syntax `app_user[target_user]` into `(app_user, Some(target_user))`.
pub fn parse_proxy_username(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if let Some(open) = trimmed.find('[')
        && trimmed.ends_with(']')
        && open > 0
    {
        let user = trimmed[..open].trim();
        let proxy = trimmed[open + 1..trimmed.len() - 1].trim();
        if !user.is_empty() && !proxy.is_empty() {
            return (user.to_string(), Some(proxy.to_string()));
        }
    }
    (trimmed.to_string(), None)
}

impl ConnectParams {
    /// The user name as Oracle Client wants it: a proxy target in brackets
    /// after the user, or alone when the sign-in is external.
    pub fn login_name(&self) -> String {
        match &self.proxy_user {
            Some(proxy) => format!("{}[{proxy}]", self.username),
            None => self.username.clone(),
        }
    }
}

/// Resolve the login for a profile. Only SQL logins apply: Oracle has no
/// Entra, cloud-IAM, or Windows-integrated path in this driver.
pub fn connect_params(profile: &ConnectionProfile) -> StudioResult<(ConnectParams, String)> {
    connect_params_at(profile, None)
}

/// [`connect_params`] dialing `endpoint` instead of the profile's own host
/// and port (see [`connect_string_at`]).
pub fn connect_params_at(
    profile: &ConnectionProfile,
    endpoint: Option<(&str, u16)>,
) -> StudioResult<(ConnectParams, String)> {
    let opts = profile.oracle_options.as_ref();
    let external_auth = opts.is_some_and(|o| o.external_auth);
    let (raw_username, password) = if external_auth {
        (String::new(), String::new())
    } else {
        match &profile.authentication {
            AuthenticationType::SqlLogin {
                username,
                secret_ref,
            } => (username.clone(), secret_ref.resolve()?),
            AuthenticationType::Integrated => {
                return Err(StudioError::NotImplemented(
                    "Integrated authentication is not supported for Oracle connections (enable External Auth in Oracle options for OS/Kerberos/Wallet auth)",
                ));
            }
            AuthenticationType::EntraDeviceCode | AuthenticationType::EntraBrowser => {
                return Err(StudioError::InvalidProfile(
                    "Microsoft Entra authentication applies to SQL Server, not Oracle Database"
                        .into(),
                ));
            }
            AuthenticationType::AwsRdsIam { .. } | AuthenticationType::GcpCloudSqlIam { .. } => {
                return Err(StudioError::InvalidProfile(
                    "Cloud IAM sign-in is not available for Oracle Database connections".into(),
                ));
            }
            AuthenticationType::AuthToken { .. } => {
                return Err(StudioError::InvalidProfile(
                    "Auth-token sign-in applies to libSQL / Turso, not Oracle Database".into(),
                ));
            }
            AuthenticationType::Warehouse(_) => {
                return Err(StudioError::InvalidProfile(
                    "Cloud warehouse sign-in is not available for Oracle Database connections"
                        .into(),
                ));
            }
            AuthenticationType::PostgresOAuth { .. } => {
                return Err(StudioError::InvalidProfile(
                    "PostgreSQL OAuth sign-in applies to PostgreSQL, not Oracle Database".into(),
                ));
            }
        }
    };
    if profile.server.trim().is_empty() {
        return Err(StudioError::InvalidProfile(
            "Oracle profile needs a server host (or a connect descriptor) in Server".into(),
        ));
    }
    let (username_no_role, parsed_role) = parse_username(&raw_username);
    let (username, parsed_proxy) = parse_proxy_username(&username_no_role);
    if !external_auth && username.is_empty() {
        return Err(StudioError::InvalidProfile(
            "Oracle profile needs a username".into(),
        ));
    }
    let role = opts
        .map(|o| o.session_role)
        .filter(|r| *r != SessionRole::Normal)
        .unwrap_or(parsed_role);
    let proxy_user = opts
        .and_then(|o| o.proxy_user.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(parsed_proxy);
    let edition = opts
        .and_then(|o| o.edition.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let call_timeout_ms = profile
        .statement_timeout_seconds
        .filter(|&s| s > 0)
        .map(|s| s.saturating_mul(1000).min(u32::MAX as u64) as u32);
    let client_identifier = opts.and_then(OracleConnectionOptions::session_client_identifier);
    let module = opts
        .and_then(OracleConnectionOptions::session_module)
        .or_else(|| {
            OracleConnectionOptions {
                module: Some(profile.application_name.clone()),
                ..Default::default()
            }
            .session_module()
        });
    let action = opts.and_then(OracleConnectionOptions::session_action);

    Ok((
        ConnectParams {
            username,
            role,
            connect_string: connect_string_at(profile, endpoint)?,
            proxy_user,
            edition,
            external_auth,
            call_timeout_ms,
            client_identifier,
            module,
            action,
        },
        password,
    ))
}

/// The client library file name on this platform.
pub fn client_library_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "libclntsh.dylib"
    } else if cfg!(target_os = "windows") {
        "oci.dll"
    } else {
        "libclntsh.so"
    }
}

/// Where the client library is looked for on this platform, for the error
/// text.
pub fn client_search_paths() -> &'static str {
    if cfg!(target_os = "macos") {
        "~/lib, /usr/local/lib, or DYLD_LIBRARY_PATH"
    } else if cfg!(target_os = "windows") {
        "a folder on PATH"
    } else {
        "LD_LIBRARY_PATH or an ldconfig directory"
    }
}

/// ODPI-C's "cannot locate the Oracle Client library" code.
const DPI_CLIENT_NOT_FOUND: i32 = 1047;

/// Whether an error from the client means the Instant Client library could
/// not be loaded (as opposed to a listener, credential, or SQL problem).
pub fn is_client_library_missing(error: &oracle::Error) -> bool {
    error.dpi_code() == Some(DPI_CLIENT_NOT_FOUND) || error.to_string().contains("DPI-1047")
}

/// The actionable message for a missing Instant Client, with the platform's
/// library name and search paths and the client's own reason appended.
pub fn client_library_missing_message(detail: &str) -> String {
    let mut message = format!(
        "Oracle Instant Client not found — SQLLY loads Oracle's client library ({lib}) when it connects. \
         Install Oracle Instant Client (Basic or Basic Light) from \
         https://www.oracle.com/database/technologies/instant-client/downloads.html, \
         put {lib} where it can be found ({paths}) or set {env} to its folder, and restart SQLLY.",
        lib = client_library_name(),
        paths = client_search_paths(),
        env = CLIENT_DIR_ENV,
    );
    let detail = detail.trim();
    if !detail.is_empty() {
        message.push_str(" (");
        message.push_str(detail);
        message.push(')');
    }
    message
}

pub fn client_library_missing_display_message(detail: &str) -> sqlly_core::DisplayMessage {
    let key = if detail.trim().is_empty() {
        "services.oracle.client_missing"
    } else {
        "services.oracle.client_missing_detail"
    };
    let message = sqlly_core::DisplayMessage::new(key, client_library_missing_message(detail))
        .with_arg("library_name", client_library_name())
        .with_arg("search_paths", client_search_paths())
        .with_arg("environment_variable", CLIENT_DIR_ENV);
    if detail.trim().is_empty() {
        message
    } else {
        message.with_arg("detail", detail.trim())
    }
}

/// Map a client error raised while connecting onto the studio's error
/// vocabulary: a missing library gets the install instructions, bad
/// credentials (ORA-01017) become an authentication failure, everything else
/// is a connection error carrying Oracle's own text.
pub fn to_connection_error(error: oracle::Error) -> StudioError {
    if is_client_library_missing(&error) {
        return StudioError::ConnectionMessage(client_library_missing_display_message(
            &error.to_string(),
        ));
    }
    let text = error.to_string();
    if error.oci_code() == Some(1017) || text.contains("ORA-01017") {
        StudioError::Authentication(text)
    } else {
        StudioError::Connection(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, SecretProvider, SecretRef};

    fn profile(server: &str, port: u16, database: Option<&str>, user: &str) -> ConnectionProfile {
        let mut p = ConnectionProfile::sql_login(
            "oracle",
            server,
            user,
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "pw".into(),
            },
        );
        p.port = port;
        p.database = database.map(str::to_string);
        p.database_type = DatabaseType::Oracle;
        p
    }

    #[test]
    fn service_name_renders_ezconnect() {
        let p = profile("db.example.com", 1521, Some("FREEPDB1"), "app");
        assert_eq!(
            connect_string(&p).unwrap(),
            "//db.example.com:1521/FREEPDB1"
        );
    }

    /// A database name never changes where the login goes: brackets, `?` and
    /// the like are refused in each form of the connect string.
    #[test]
    fn a_database_name_cannot_change_the_address() {
        let tls = OracleConnectionOptions {
            use_tcps: true,
            ..OracleConnectionOptions::default()
        };
        for name in [
            "s)", "(s", "s=t", "s?a=b", "s,t", "s;t", "s t", "s\nt", "s\"t", "s't", "s\\t", "s@t",
            "s&t", "s%28", "s[t]",
        ] {
            for database in [name.to_string(), format!("SID:{name}")] {
                let plain = profile("db", 1521, Some(&database), "app");
                let secure = with_options("db", Some(&database), tls.clone());
                for own in [&plain, &secure] {
                    for endpoint in [None, Some(("127.0.0.1", 9))] {
                        let error = connect_string_at(own, endpoint).unwrap_err();
                        let key = message_key(error);
                        let key = key.as_deref();
                        assert_eq!(
                            key,
                            Some("services.oracle.service_name_invalid"),
                            "{database}"
                        );
                    }
                }
            }
        }
        let secure = with_options("//db/s=t", None, tls);
        assert!(connect_string(&secure).is_err());
        for database in [
            "ORCL",
            "my-app_1.example.com",
            "pdb1.sub0123.vcn.oraclevcn.com",
            "abc_db_high.adb.oraclecloud.com",
            "SYS$USERS",
            "C##X",
            "svc:dedicated/inst1",
        ] {
            let own = profile("db", 1521, Some(database), "app");
            assert_eq!(
                connect_string(&own).unwrap(),
                format!("//db:1521/{database}")
            );
        }
    }

    #[test]
    fn zero_port_falls_back_to_1521() {
        let p = profile("host", 0, Some("orcl"), "app");
        assert_eq!(connect_string(&p).unwrap(), "//host:1521/orcl");
    }

    #[test]
    fn sid_prefix_renders_a_descriptor() {
        let p = profile("host", 1522, Some("sid:ORCL"), "app");
        assert_eq!(
            connect_string(&p).unwrap(),
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=host)(PORT=1522))(CONNECT_DATA=(SID=ORCL)))"
        );
        assert_eq!(strip_sid_prefix("SID: ORCL "), Some("ORCL"));
        assert_eq!(strip_sid_prefix("SID:"), None);
        assert_eq!(strip_sid_prefix("FREEPDB1"), None);
    }

    #[test]
    fn descriptor_and_ezconnect_servers_pass_through() {
        let p = profile(
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCPS)(HOST=h)(PORT=2484))(CONNECT_DATA=(SERVICE_NAME=s)))",
            1521,
            Some("ignored"),
            "app",
        );
        assert!(connect_string(&p).unwrap().starts_with("(DESCRIPTION="));
        let p = profile("host:1521/svc", 1521, None, "app");
        assert_eq!(connect_string(&p).unwrap(), "host:1521/svc");
        // A tnsnames alias: no database, no slash, no descriptor.
        let p = profile("PRODDB", 1521, None, "app");
        assert_eq!(connect_string(&p).unwrap(), "PRODDB");
    }

    /// A tunnel rewrites only the plain host + port shape; descriptors,
    /// EZConnect strings and aliases carry their own address and stay put.
    #[test]
    fn tunnel_endpoint_rewrites_only_plain_host_and_port() {
        let p = profile("db.example.com", 1521, Some("FREEPDB1"), "app");
        assert!(uses_plain_endpoint(&p));
        assert_eq!(
            connect_string_at(&p, Some(("127.0.0.1", 40123))).unwrap(),
            "//127.0.0.1:40123/FREEPDB1"
        );
        let p = profile("db.example.com", 1521, Some("SID:ORCL"), "app");
        assert_eq!(
            connect_string_at(&p, Some(("127.0.0.1", 40123))).unwrap(),
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=127.0.0.1)(PORT=40123))(CONNECT_DATA=(SID=ORCL)))"
        );
        let p = profile("host:1521/svc", 1521, None, "app");
        assert!(!uses_plain_endpoint(&p));
        assert_eq!(
            connect_string_at(&p, Some(("127.0.0.1", 40123))).unwrap(),
            "host:1521/svc"
        );
        let p = profile("(DESCRIPTION=(ADDRESS=(HOST=h)))", 1521, Some("x"), "app");
        assert!(!uses_plain_endpoint(&p));
        assert!(
            connect_string_at(&p, Some(("127.0.0.1", 1)))
                .unwrap()
                .starts_with("(DESCRIPTION=")
        );
        let p = profile("PRODDB", 1521, None, "app");
        assert!(!uses_plain_endpoint(&p));
        assert_eq!(
            connect_string_at(&p, Some(("127.0.0.1", 1))).unwrap(),
            "PRODDB"
        );
        let (params, _) = connect_params_at(
            &profile("db.example.com", 1521, Some("FREEPDB1"), "app"),
            Some(("localhost", 9)),
        )
        .unwrap();
        assert_eq!(params.connect_string, "//localhost:9/FREEPDB1");
    }

    #[test]
    fn username_suffix_selects_the_role() {
        assert_eq!(
            parse_username("sys AS SYSDBA"),
            ("sys".to_string(), SessionRole::Sysdba)
        );
        assert_eq!(
            parse_username("SYS as sysoper "),
            ("SYS".to_string(), SessionRole::Sysoper)
        );
        assert_eq!(
            parse_username("scott"),
            ("scott".to_string(), SessionRole::Normal)
        );
    }

    #[test]
    fn connect_params_reject_non_sql_logins_and_blank_servers() {
        let mut p = profile("host", 1521, Some("svc"), "sys as sysdba");
        let (params, password) = connect_params(&p).unwrap();
        assert_eq!(params.username, "sys");
        assert_eq!(params.role, SessionRole::Sysdba);
        assert_eq!(params.connect_string, "//host:1521/svc");
        assert_eq!(password, "pw");

        p.authentication = AuthenticationType::Integrated;
        assert!(matches!(
            connect_params(&p).unwrap_err(),
            StudioError::NotImplemented(_)
        ));
        let blank = profile("   ", 1521, Some("svc"), "app");
        assert!(matches!(
            connect_params(&blank).unwrap_err(),
            StudioError::InvalidProfile(_)
        ));
    }

    #[test]
    fn missing_client_message_names_library_paths_and_env() {
        let message = client_library_missing_message(
            "DPI-1047: Cannot locate a 64-bit Oracle Client library",
        );
        assert!(message.starts_with("Oracle Instant Client not found"));
        assert!(message.contains(client_library_name()));
        assert!(message.contains(CLIENT_DIR_ENV));
        assert!(message.contains("restart SQLLY"));
        assert!(message.ends_with("(DPI-1047: Cannot locate a 64-bit Oracle Client library)"));
        assert!(client_library_missing_message("").ends_with("restart SQLLY."));
    }

    #[test]
    fn dpi_1047_maps_to_the_install_instructions() {
        let error = oracle::Error::new(
            oracle::ErrorKind::DpiError,
            "DPI-1047: Cannot locate a 64-bit Oracle Client library: \"libclntsh.dylib\"",
        );
        assert!(is_client_library_missing(&error));
        match to_connection_error(error) {
            StudioError::ConnectionMessage(message) => {
                assert!(
                    message
                        .fallback()
                        .starts_with("Oracle Instant Client not found")
                );
                assert_eq!(message.key(), Some("services.oracle.client_missing_detail"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let listener =
            oracle::Error::new(oracle::ErrorKind::OciError, "ORA-12541: TNS:no listener");
        assert!(!is_client_library_missing(&listener));
        assert!(matches!(
            to_connection_error(listener),
            StudioError::Connection(text) if text.contains("ORA-12541")
        ));
        let denied = oracle::Error::new(
            oracle::ErrorKind::OciError,
            "ORA-01017: invalid username/password; logon denied",
        );
        assert!(matches!(
            to_connection_error(denied),
            StudioError::Authentication(_)
        ));
    }

    fn with_options(
        server: &str,
        database: Option<&str>,
        o: OracleConnectionOptions,
    ) -> ConnectionProfile {
        let mut p = profile(server, 1521, database, "app");
        p.oracle_options = o.normalized();
        p
    }

    fn message_key(error: StudioError) -> Option<String> {
        match error {
            StudioError::InvalidProfileMessage(m) => m.key().map(str::to_string),
            other => panic!("unexpected {other:?}"),
        }
    }

    fn temp_dir() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sqlly-ora-{}", sqlly_core::ConnectionId::new().0));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tls_and_wallet_options_become_a_descriptor() {
        let options = OracleConnectionOptions {
            use_tcps: true,
            ssl_server_dn_match: true,
            wallet_dir: Some("/etc/my wallet".into()),
            ..Default::default()
        };
        let expected = "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCPS)(HOST=db)(PORT=1521))(CONNECT_DATA=(SERVICE_NAME=S))(SECURITY=(MY_WALLET_DIRECTORY=\"/etc/my wallet\")(SSL_SERVER_DN_MATCH=yes)))";
        let plain = with_options("db", Some("S"), options.clone());
        assert_eq!(connect_string(&plain).unwrap(), expected);
        let ez = with_options("//db/S", None, options.clone());
        assert_eq!(connect_string(&ez).unwrap(), expected);
        let plus = with_options("db:1521/S?expire_time=2", None, options.clone());
        assert_eq!(
            message_key(connect_string(&plus).unwrap_err()).as_deref(),
            Some("services.oracle.ezconnect_options")
        );
        assert_eq!(
            message_key(connect_string_at(&plain, Some(("127.0.0.1", 9))).unwrap_err()).as_deref(),
            Some("services.oracle.name_check_through_tunnel")
        );
        let unchecked = with_options(
            "db",
            Some("SID:X"),
            OracleConnectionOptions {
                use_tcps: true,
                ..Default::default()
            },
        );
        assert_eq!(
            connect_string_at(&unchecked, Some(("127.0.0.1", 9))).unwrap(),
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCPS)(HOST=127.0.0.1)(PORT=9))(CONNECT_DATA=(SID=X))(SECURITY=(SSL_SERVER_DN_MATCH=no)))"
        );
    }

    #[test]
    fn an_alias_resolves_in_the_connections_own_folder() {
        let dir = temp_dir();
        std::fs::write(
            dir.join("tnsnames.ora"),
            "db_high = (description=(address=(protocol=tcps)(host=adb)(port=1522))(connect_data=(service_name=x))(security=(ssl_server_dn_match=yes)))",
        )
        .unwrap();
        let options = OracleConnectionOptions {
            tns_admin: Some(dir.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let found = connect_string(&with_options("DB_HIGH", None, options.clone())).unwrap();
        assert!(found.contains("(host=adb)"), "{found}");
        assert!(!found.contains("MY_WALLET_DIRECTORY"), "{found}");
        // The folder of an Autonomous Database download is also its wallet.
        std::fs::write(dir.join("cwallet.sso"), "").unwrap();
        let found = connect_string(&with_options("DB_HIGH", None, options.clone())).unwrap();
        assert!(found.contains("(SECURITY=(MY_WALLET_DIRECTORY="), "{found}");
        assert!(found.contains("(ssl_server_dn_match=yes)"), "{found}");
        assert_eq!(
            message_key(connect_string(&with_options("other", None, options)).unwrap_err())
                .as_deref(),
            Some("services.oracle.alias_not_found_in_folder")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn options_and_shortcuts_give_the_same_login() {
        let mut p = profile("h", 1521, Some("s"), "app[hr] as sysdba");
        let (from_name, _) = connect_params(&p).unwrap();
        assert_eq!(from_name.login_name(), "app[hr]");
        assert_eq!(from_name.role, SessionRole::Sysdba);
        p = with_options(
            "h",
            Some("s"),
            OracleConnectionOptions {
                session_role: SessionRole::Sysdba,
                proxy_user: Some("hr".into()),
                ..Default::default()
            },
        );
        let (from_options, _) = connect_params(&p).unwrap();
        assert_eq!(from_options, from_name);

        p.oracle_options.as_mut().unwrap().external_auth = true;
        let (external, password) = connect_params(&p).unwrap();
        assert_eq!(external.login_name(), "[hr]");
        assert!(external.external_auth && password.is_empty());
    }
}
