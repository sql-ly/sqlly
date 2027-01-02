//! Opening a warm `tiberius` client from a [`ConnectionProfile`] — TCP + TLS +
//! LOGIN7 config, authentication (SQL login, Microsoft Entra, Azure SQL
//! gateway login routing) — plus server-side cancellation of a running query.

use std::sync::Arc;

use crate::ssh::DialPoint;
use sqlly_core::{AuthenticationType, ConnectionProfile, StudioError, StudioResult};
use tiberius::{AuthMethod, Client, Config, EncryptionLevel};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::tds::cancel::{Gate, IDENTITY_SQL, Killable, LOGIN_TIME_SQL, TdsCancelHandle};
use crate::tds::execute::execute_batch_on_client;

/// The driver's client.
pub(super) type Wire = Client<Compat<TcpStream>>;

/// Concrete `tiberius` client wrapper used throughout this crate. Public so
/// long-running hosts (the persistent engine) can hold and reuse a warm client
/// across queries via [`open_client`] / [`crate::tds::execute_on_client`].
///
/// Tracks what the session told about itself (immutable for the lifetime of a TDS
/// physical connection) and last live activity timestamp so warm-pool checkouts
/// can build a [`TdsCancelHandle`] without an extra round trip on every query while the connection is already known-fresh.
pub struct TdsClient {
    /// Gone only while this is being dropped.
    connection: Option<Wire>,
    session: Killable,
    /// Shared with the cancel handle of the statement that runs now.
    gate: Arc<Gate<Wire>>,
    last_activity: std::time::Instant,
    /// Where this session was dialed, for a cancel.
    dial: DialPoint,
}

impl TdsClient {
    /// Whether a transaction is open, as the server last reported it.
    pub fn transaction_open(&self) -> bool {
        self.wire().transaction_open()
    }

    /// How many transactions the server has reported as committed here.
    pub fn transactions_committed(&self) -> u64 {
        self.wire().transactions_committed()
    }

    /// How many it has reported as rolled back.
    pub fn transactions_rolled_back(&self) -> u64 {
        self.wire().transactions_rolled_back()
    }

    pub(super) fn new(connection: Wire, dial: DialPoint) -> Self {
        Self {
            connection: Some(connection),
            session: Killable::Unknown,
            gate: Gate::armed(),
            last_activity: std::time::Instant::now(),
            dial,
        }
    }

    fn wire(&self) -> &Wire {
        self.connection.as_ref().expect("open until dropped")
    }

    /// The cancel handle for the next statement. Whatever ran before can no
    /// longer be cancelled. `None` once a cancel ended the session.
    pub fn cached_cancel_handle(&mut self, profile: &ConnectionProfile) -> Option<TdsCancelHandle> {
        // With a KILL on its way there is nothing left to cancel.
        if !self.gate.end() {
            return None;
        }
        self.gate = Gate::armed();
        Some(TdsCancelHandle {
            profile: profile.clone(),
            dial: self.dial.clone(),
            session: self.session.clone(),
            gate: self.gate.clone(),
        })
    }

    /// The statement is over: from now on its cancel handle does nothing.
    /// `false` when a cancel came first; the session is lost then, and the
    /// client must not be used again.
    #[must_use]
    pub fn outlived_cancel(&self) -> bool {
        self.gate.end()
    }

    /// How long this client has sat idle since connect or its last live query
    /// or probe.
    pub fn idle_for(&self) -> std::time::Duration {
        self.last_activity.elapsed()
    }

    /// Record live server activity on this connection.
    pub fn touch(&mut self) {
        self.last_activity = std::time::Instant::now();
    }
}

impl std::ops::Deref for TdsClient {
    type Target = Client<Compat<TcpStream>>;

    fn deref(&self) -> &Self::Target {
        self.wire()
    }
}

impl std::ops::DerefMut for TdsClient {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection.as_mut().expect("open until dropped")
    }
}

impl Drop for TdsClient {
    /// While a KILL is on its way, the connection outlives the client: its
    /// session number must not go to somebody else.
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            drop(self.gate.retire(connection));
        }
    }
}

/// How long a new session may take to say who it is.
const SESSION_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Establish a warm `tiberius` client for a profile without running a query.
///
/// Exposed so long-running hosts (the persistent engine) can cache and reuse a
/// live connection across requests instead of paying the TCP + TLS + LOGIN7
/// handshake (~170ms locally) on every query. The actual SELECT is sub-millisecond,
/// so connection reuse is the single largest latency win.
pub async fn open_client(profile: &ConnectionProfile) -> StudioResult<TdsClient> {
    let mut client = connect(profile).await?;
    let limit = profile.timeout().min(SESSION_LIMIT);
    let answer = tokio::time::timeout(limit, read_session(&mut client)).await;
    match answer {
        Ok(Ok(session)) => client.session = session,
        // An answer may still be outstanding on this connection, or a setting
        // not be back. The next one asks nothing, and nothing in it is killed.
        // If the server is gone, that one fails too.
        failed => {
            tracing::warn!(
                ?failed,
                "sql server did not say which session this is; connecting again"
            );
            client = connect(profile).await?;
        }
    }
    apply_startup_sql(&mut client, profile).await?;
    Ok(client)
}

async fn apply_startup_sql(
    client: &mut TdsClient,
    profile: &ConnectionProfile,
) -> StudioResult<()> {
    let Some(batches) = sqlly_core::startup_sql_batches(profile) else {
        return Ok(());
    };
    for batch in batches {
        execute_batch_on_client(client, batch)
            .await
            .map_err(sqlly_core::startup_sql_failed)?;
    }
    Ok(())
}

/// Obtain a cancellation handle for the client's connection, once the server
/// has answered that the session is still there. Must be called while the
/// client is idle.
pub async fn cancel_handle(
    client: &mut TdsClient,
    profile: &ConnectionProfile,
) -> StudioResult<TdsCancelHandle> {
    probe(client).await?;
    client.touch();
    client.cached_cancel_handle(profile).ok_or_else(|| {
        StudioError::Connection("the session was ended by an earlier cancel".to_string())
    })
}

async fn probe(client: &mut TdsClient) -> StudioResult<()> {
    let failed = |e| StudioError::QueryExecution(format!("spid probe failed: {e}"));
    let answer = client.simple_query("SELECT @@SPID").await.map_err(failed)?;
    let Some(row) = answer.into_row().await.map_err(failed)? else {
        return Err(StudioError::QueryExecutionMessage(
            sqlly_core::DisplayMessage::new(
                "services.tds.errors.spid_no_row",
                "Query execution error: spid probe returned no row",
            ),
        ));
    };
    // Under SHOWPLAN the answer is the text of a plan.
    if row.try_get::<i16, _>(0).ok().flatten().is_none() {
        return Err(StudioError::QueryExecutionMessage(
            sqlly_core::DisplayMessage::new(
                "services.tds.errors.spid_no_value",
                "Query execution error: spid probe returned no value",
            ),
        ));
    }
    Ok(())
}

/// Asks the session who it is, before any setting of the user's applies. The
/// number and the login time stay the same as long as the connection is open:
/// SQLLY never resets one. An error means that the client cannot be used.
async fn read_session(client: &mut TdsClient) -> Result<Killable, tiberius::error::Error> {
    let Some(row) = first_row(client, IDENTITY_SQL).await? else {
        return Ok(Killable::Unknown);
    };
    let implicit: Option<i32> = row.try_get(0).ok().flatten();
    let spid = row.try_get(1).ok().flatten();
    let server: Option<&str> = row.try_get(2).ok().flatten();
    let allowed = row.try_get(3).ok().flatten();
    let Some(implicit) = implicit.filter(|_| allowed != Some(0)) else {
        return Ok(Killable::read(spid, server, None, allowed));
    };
    // Reading a view would begin a transaction. Whatever becomes of the view,
    // the setting has to be back before the user's first statement: without
    // it, that would be saved at once.
    if implicit != 0 {
        set(client, "SET IMPLICIT_TRANSACTIONS OFF").await?;
    }
    let login = first_row(client, LOGIN_TIME_SQL).await?;
    if implicit != 0 {
        set(client, "SET IMPLICIT_TRANSACTIONS ON").await?;
    }
    let login_time = login
        .as_ref()
        .and_then(|row| row.try_get::<&str, _>(0).ok().flatten());
    Ok(Killable::read(spid, server, login_time, allowed))
}

/// `None` also when the server refuses the query: not every service that
/// speaks TDS has all of it.
async fn first_row(
    client: &mut TdsClient,
    sql: &str,
) -> Result<Option<tiberius::Row>, tiberius::error::Error> {
    let rows = match client.simple_query(sql).await {
        Ok(answer) => answer.into_first_result().await,
        Err(error) => Err(error),
    };
    match rows {
        Ok(rows) => Ok(rows.into_iter().next()),
        Err(tiberius::error::Error::Server(error)) => {
            tracing::debug!(%error, "sql server session cannot be told from others");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn set(client: &mut TdsClient, sql: &str) -> Result<(), tiberius::error::Error> {
    client.simple_query(sql).await?.into_results().await?;
    Ok(())
}

pub(crate) async fn connect(profile: &ConnectionProfile) -> StudioResult<TdsClient> {
    crate::ssh::open_before_secret(profile).await?;
    sqlly_core::external_secret::open(profile, |ready| Box::pin(connect_ready(ready))).await
}

async fn connect_ready(profile: &ConnectionProfile) -> StudioResult<TdsClient> {
    let dial = crate::ssh::TunnelManager::global().dial(profile).await?;
    connect_to(&dial, profile, ColdStart::Wait).await
}

/// What a connect does when the database is not available yet.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ColdStart {
    Wait,
    /// One attempt. A cancel must not wait: by the time the database answers,
    /// the statement is long over.
    GiveUp,
}

impl ColdStart {
    /// Whether there is time for another attempt, `elapsed` into a connect.
    fn tries_again(self, timeout: std::time::Duration, elapsed: std::time::Duration) -> bool {
        self == Self::Wait
            && timeout.max(COLD_START_BUDGET).saturating_sub(elapsed) > COLD_START_PAUSE
    }
}

pub(super) async fn connect_to(
    dial: &DialPoint,
    profile: &ConnectionProfile,
    cold_start: ColdStart,
) -> StudioResult<TdsClient> {
    let _open = dial.hold()?;
    let (host, port) = (dial.host.as_str(), dial.port);
    // The config names the server (TLS certificate name, LOGIN7 server
    // name, Azure gateway routing); the socket goes to `host:port`, which is
    // the local end of an SSH tunnel or proxy when the profile has one.
    let timeout = profile.timeout();
    // Bound the entire connect sequence (TCP connect + TLS handshake + login).
    // Without this, a stalled handshake or an unreachable/unresponsive server
    // blocks forever, which previously wedged the engine's query task with no
    // terminal frame (the client UI stuck on "Query Running" indefinitely).
    let started = std::time::Instant::now();
    // The answer of a database that is not available yet (error 40613), kept
    // so that running out of time reports it rather than a bare timeout.
    let mut unavailable: Option<StudioError> = None;
    loop {
        let budget = if unavailable.is_some() {
            timeout.max(COLD_START_BUDGET)
        } else {
            timeout
        };
        let left = budget.saturating_sub(started.elapsed());
        match tokio::time::timeout(left, connect_once(host, port, profile)).await {
            Ok(Ok(connection)) => return Ok(TdsClient::new(connection, dial.clone())),
            Ok(Err(failure)) if failure.database_unavailable => {
                if !cold_start.tries_again(timeout, started.elapsed()) {
                    return Err(failure.error);
                }
                tracing::info!(server = %profile.server.trim(), "database is not available yet; trying again");
                unavailable = Some(failure.error);
                tokio::time::sleep(COLD_START_PAUSE).await;
            }
            Ok(Err(failure)) => return Err(failure.error),
            Err(_) => {
                return Err(unavailable.unwrap_or_else(|| {
                    StudioError::Connection(format!(
                        "connection timed out after {}s",
                        timeout.as_secs()
                    ))
                }));
            }
        }
    }
}

/// How long a connect keeps trying once the server has said its database is
/// not available (error 40613). A paused SQL database starts on the first
/// connect and answers with this error until it is up.
const COLD_START_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);
const COLD_START_PAUSE: std::time::Duration = std::time::Duration::from_secs(5);

struct ConnectFailure {
    error: StudioError,
    /// Error 40613 from Azure SQL or Fabric, which a later try can get past.
    database_unavailable: bool,
}

impl From<StudioError> for ConnectFailure {
    fn from(error: StudioError) -> Self {
        Self {
            error,
            database_unavailable: false,
        }
    }
}

impl ConnectFailure {
    fn login(profile: &ConnectionProfile, server: &str, err: tiberius::error::Error) -> Self {
        Self {
            database_unavailable: is_routable_sql_host(&profile.server)
                && server_error_code(&err) == Some(40613),
            error: login_error(server, err),
        }
    }
}

fn server_error_code(err: &tiberius::error::Error) -> Option<u32> {
    match err {
        tiberius::error::Error::Server(token) => Some(token.code()),
        _ => None,
    }
}

/// One dial and login, following at most one routing redirect.
async fn connect_once(
    host: &str,
    port: u16,
    profile: &ConnectionProfile,
) -> Result<Wire, ConnectFailure> {
    let config = config_from_profile(profile)?;
    let server = profile.server.trim();
    match dial_and_login(host, port, config, profile).await? {
        Ok(client) => Ok(client),
        // A gateway (Azure SQL redirect policy, Fabric) may answer the
        // login with "connect to this host instead". tiberius leaves
        // following it to the caller; follow it once, and only on a
        // direct connection between Microsoft SQL hosts.
        Err(tiberius::error::Error::Routing {
            host: target,
            port: to_port,
        }) if routing_allowed(profile, host, port, routing_host(&target)) => {
            // Fabric routes to `host\instance`. Like Microsoft's own
            // drivers, dial and check the certificate against the host
            // and send the whole target as the login's server name, so
            // the gateway's backend knows which instance is wanted.
            let to_host = routing_host(&target);
            let mut config = config_from_profile(profile)?;
            config.host(&target);
            config.hostname_in_certificate(to_host);
            config.port(to_port);
            dial_and_login(to_host, to_port, config, profile)
                .await?
                .map_err(|err| ConnectFailure::login(profile, to_host, err))
        }
        Err(err) => Err(ConnectFailure::login(profile, server, err)),
    }
}

/// Opens the socket to `host:port` and runs TLS + LOGIN7 with `config`. The
/// outer error is a socket failure; the inner one is tiberius's login result,
/// kept raw so a routing redirect can be told apart.
async fn dial_and_login(
    host: &str,
    port: u16,
    config: Config,
    profile: &ConnectionProfile,
) -> StudioResult<Result<Wire, tiberius::error::Error>> {
    let tcp = crate::tcp_dial::connect(&dial_address(host, port))
        .await
        .map_err(|err| connection_error(profile.server.trim(), &err.to_string()))?;
    tcp.set_nodelay(true)
        .map_err(|err| StudioError::Connection(err.to_string()))?;
    // Best effort, like the PostgreSQL and MySQL drivers: a refused
    // socket option must not cost the connection.
    if let Err(err) = crate::tcp_keepalive::apply(&tcp) {
        tracing::warn!(server = %profile.server.trim(), %err, "could not enable TCP keepalive");
    }
    Ok(Client::connect(config, tcp.compat_write()).await)
}

/// Host suffixes of Microsoft-run SQL gateways whose routing redirects are
/// followed: Azure SQL (public, China, US Government clouds) and Microsoft
/// Fabric warehouses, SQL analytics endpoints and SQL databases.
const ROUTABLE_SQL_SUFFIXES: [&str; 5] = [
    ".database.windows.net",
    ".database.chinacloudapi.cn",
    ".database.usgovcloudapi.net",
    ".fabric.microsoft.com",
    ".pbidedicated.windows.net",
];

/// The host part of a routing target: Fabric's gateways name
/// `host\instance`, Azure SQL's a bare host.
fn routing_host(target: &str) -> &str {
    target.split_once('\\').map_or(target, |(host, _)| host)
}

fn is_routable_sql_host(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    !lower.is_empty()
        && lower
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        && ROUTABLE_SQL_SUFFIXES
            .iter()
            .any(|suffix| lower.strip_suffix(suffix).is_some_and(|p| !p.is_empty()))
}

/// Whether a routing redirect to `to_host` may be followed: the socket went
/// straight to the profile's server (no SSH tunnel or proxy, which could not
/// reach another host), and both the server and the target are Microsoft SQL
/// gateway hosts, so the Entra token or password never leaves them.
fn routing_allowed(profile: &ConnectionProfile, dialed: &str, port: u16, to_host: &str) -> bool {
    let server = profile.server.trim();
    dialed.trim().eq_ignore_ascii_case(server)
        && port == profile.port
        && is_routable_sql_host(server)
        && is_routable_sql_host(to_host)
}

/// Where the socket goes: the transport endpoint ([`TunnelManager`]'s local
/// end of an SSH tunnel or proxy, or the server itself for a direct
/// connection).
///
/// [`TunnelManager`]: crate::ssh::TunnelManager
fn dial_address(host: &str, port: u16) -> String {
    format!("{}:{port}", host.trim())
}

/// The error for a failed TLS handshake or login. A server that only offers
/// TLS 1.0 or 1.1 gets a message naming the cause and the fix; SQLLY never
/// falls back to those versions, so the raw rustls text ("peer is
/// incompatible") would leave the user with nothing to act on.
fn login_error(server: &str, err: tiberius::error::Error) -> StudioError {
    // Fabric's own explanation first: there 18456 can also mean a wrong
    // database name.
    if let Some(message) = server_error_code(&err)
        .and_then(|code| fabric_login_message(server, code, &err.to_string()))
    {
        return StudioError::ConnectionMessage(message);
    }
    if err.code().is_some_and(is_refused_login) {
        return StudioError::Authentication(err.to_string());
    }
    if !is_legacy_tls_only(&err) {
        return StudioError::Connection(err.to_string());
    }
    StudioError::ConnectionMessage(
        sqlly_core::DisplayMessage::new(
            "services.errors.sql_server_legacy_tls",
            format!(
                "Connection error: {server} only offers TLS 1.0 or 1.1, and SQLLY requires TLS 1.2 or newer. \
                 Install the TLS 1.2 update for the server (Microsoft publishes one for SQL Server 2008 R2, 2012 and 2014) or upgrade SQL Server. \
                 Turning off Encrypt does not help: SQL Server still uses TLS to protect the login."
            ),
        )
        .with_arg("server", server),
    )
}

/// "Login failed for user": a wrong password, or a login that has ended.
fn is_refused_login(code: u32) -> bool {
    code == 18456
}

/// What a login error means on a Fabric SQL endpoint, added after the
/// server's own text. Only errors Microsoft documents for it are explained:
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/connectivity>
fn fabric_login_message(
    server: &str,
    code: u32,
    detail: &str,
) -> Option<sqlly_core::DisplayMessage> {
    let host = server.trim().to_ascii_lowercase();
    if !host.ends_with(".fabric.microsoft.com") && !host.ends_with(".pbidedicated.windows.net") {
        return None;
    }
    let (key, hint) = match code {
        18456 if detail.contains("the database was not found") => (
            "services.errors.fabric_database_not_found",
            "Sign-in worked, but the database name is wrong or this account may not open it. The server gives the same answer for both.",
        ),
        40613 => (
            "services.errors.fabric_database_unavailable",
            "The database did not become available in time. One that was paused can take a minute to start; try again shortly.",
        ),
        40615 => (
            "services.errors.fabric_firewall",
            "A firewall rule on the Fabric side blocks this computer's address. An administrator changes it in the workspace or tenant network settings.",
        ),
        6005 | 6008 | 24804 => (
            "services.errors.fabric_transient",
            "Microsoft documents this error as temporary. Try again.",
        ),
        _ => return None,
    };
    Some(
        sqlly_core::DisplayMessage::new(key, format!("Connection error: {detail}\n{hint}"))
            .with_arg("detail", detail),
    )
}

/// Whether a connect failed because the server only speaks TLS older than
/// 1.2: it answered with a TLS 1.0/1.1 ServerHello (rustls refuses it), or
/// it rejected our TLS 1.2+ hello with a `protocol_version` alert. tiberius
/// hands the rustls error over as text inside an I/O error, so the check
/// compares against rustls's own rendering of exactly those two errors.
fn is_legacy_tls_only(err: &tiberius::error::Error) -> bool {
    let text = match err {
        tiberius::error::Error::Io { message, .. } => message.as_str(),
        tiberius::error::Error::Tls(message) => message.as_str(),
        _ => return false,
    };
    [
        rustls::Error::PeerIncompatible(rustls::PeerIncompatible::ServerDoesNotSupportTls12Or13),
        rustls::Error::AlertReceived(rustls::AlertDescription::ProtocolVersion),
    ]
    .iter()
    .any(|known| text.contains(&known.to_string()))
}

fn connection_error(hostname: &str, error: &str) -> StudioError {
    let message = connection_error_message(hostname, error);
    if message.starts_with("We couldn't find the hostname") {
        StudioError::ConnectionMessage(
            sqlly_core::DisplayMessage::new(
                "services.errors.connection_hostname_not_found",
                format!("Connection error: {message}"),
            )
            .with_arg("hostname", hostname),
        )
    } else {
        crate::connect_hint::connection_with_local_network_hint(error.to_string())
    }
}

fn connection_error_message(hostname: &str, error: &str) -> String {
    let error_lowercase = error.to_ascii_lowercase();
    if error_lowercase.contains("failed to lookup address information")
        || error_lowercase.contains("nodename nor servname provided, or not known")
        || error_lowercase.contains("name or service not known")
        || error_lowercase.contains("no such host is known")
        || error_lowercase.contains("temporary failure in name resolution")
    {
        format!("We couldn't find the hostname \"{hostname}\". Make sure you entered it correctly.")
    } else {
        crate::connect_hint::with_local_network_hint(error.to_string())
    }
}

fn encryption_level(profile: &ConnectionProfile) -> EncryptionLevel {
    match (profile.encrypt, profile.tls_direct) {
        (true, true) => EncryptionLevel::Strict,
        (true, false) => EncryptionLevel::Required,
        (false, _) => EncryptionLevel::Off,
    }
}

fn config_from_profile(profile: &ConnectionProfile) -> StudioResult<Config> {
    let mut config = Config::new();
    let server = profile.server.trim();
    if server.is_empty() {
        return Err(StudioError::InvalidProfile(
            "server is required".to_string(),
        ));
    }
    config.host(server);
    config.port(profile.port);
    config.application_name(&profile.application_name);
    if let Some(database) = profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|db| !db.is_empty())
    {
        config.database(database);
    }
    let encryption = encryption_level(profile);
    config.encryption(encryption);
    // Strict encryption (TDS 8.0) always checks the certificate.
    if profile.trust_server_certificate && encryption != EncryptionLevel::Strict {
        config.trust_cert();
    }
    // tiberius 0.13 introduced bounded defaults for both of its timeout knobs
    // (15s handshake, 30s per server round-trip while reading results). The
    // handshake is already bounded by `profile.timeout()` in `connect`, and a
    // SQL client must let a long-running statement (a big sort, a slow
    // procedure, a WAITFOR) run until the user cancels it or the profile's
    // statement timeout fires — so restore the pre-0.13 wait-indefinitely
    // behaviour for both.
    config.handshake_timeout(None);
    config.command_timeout(None);
    // Request the maximum TDS packet size (SQL Server negotiates down
    // automatically if its server-side max packet size is smaller), cutting
    // packet framing and TLS record overhead by ~8x compared to the 4096-byte
    // default on large result sets.
    config.packet_size(32767);

    let auth = match &profile.authentication {
        AuthenticationType::SqlLogin {
            username,
            secret_ref,
        } => {
            let password = resolve_secret(secret_ref)?;
            let login = azure_sql_login(server, username);
            AuthMethod::sql_server(login, password)
        }
        AuthenticationType::EntraDeviceCode | AuthenticationType::EntraBrowser => {
            // The interactive device-code / browser flow (sqlly-security's
            // EntraIdAuthProvider) yields an AAD access token that the UI caches
            // and exposes to the transport. The persistent engine sends it on the
            // request profile; one-shot CLI execution can still use environment
            // variables for compatibility.
            let token = profile
                .runtime_entra_access_token
                .clone()
                .map(Ok)
                .unwrap_or_else(|| entra_access_token(server))?;
            AuthMethod::aad_token(token)
        }
        AuthenticationType::Integrated => {
            // Integrated (SSPI/Kerberos) auth requires a platform-specific
            // tiberius feature that is not enabled in this build. Surface a
            // precise, actionable error rather than a generic NotImplemented.
            return Err(StudioError::Authentication(
                "integrated authentication requires the platform integrated-auth feature; \
                 use SQL or Microsoft Entra authentication on this build"
                    .to_string(),
            ));
        }
        AuthenticationType::AwsRdsIam { .. } | AuthenticationType::GcpCloudSqlIam { .. } => {
            return Err(StudioError::InvalidProfile(
                "Cloud IAM authentication applies to PostgreSQL and MySQL, not SQL Server".into(),
            ));
        }
        AuthenticationType::AuthToken { .. } => {
            return Err(StudioError::InvalidProfile(
                "Auth-token sign-in applies to libSQL / Turso, not SQL Server".into(),
            ));
        }
        AuthenticationType::Warehouse(_) => {
            return Err(StudioError::InvalidProfile(
                "Cloud warehouse sign-in is not available for SQL Server connections".into(),
            ));
        }
        AuthenticationType::PostgresOAuth { .. } => {
            return Err(StudioError::InvalidProfile(
                "PostgreSQL OAuth sign-in applies to PostgreSQL, not SQL Server".into(),
            ));
        }
    };
    config.authentication(auth);

    Ok(config)
}

/// Whether `host` is an Azure SQL **Database** logical-server endpoint reached
/// through the multi-tenant gateway (as opposed to a Managed Instance).
///
/// Azure SQL Database servers are addressed as `<server>.database.windows.net`,
/// a single label in front of the well-known suffix. Managed Instance carries
/// an extra DNS-zone label (`<instance>.<zone>.database.windows.net`) and is a
/// full SQL Server engine that does NOT use the gateway's user-name routing, so
/// it is deliberately excluded here.
fn is_azure_sql_db_gateway(host: &str) -> bool {
    host.to_ascii_lowercase()
        .strip_suffix(".database.windows.net")
        .is_some_and(|prefix| !prefix.is_empty() && !prefix.contains('.'))
}

/// Normalizes a SQL-authentication user name for Azure SQL Database.
///
/// The Azure SQL Database gateway determines the target logical server from the
/// segment *after the final `@`* in the login name. A login whose own name
/// contains `@` — e.g. `dba@contoso.com` — is therefore misread as a
/// request for server `contoso.com`, and the gateway fails the login
/// with error 40532 ("Cannot open server '<x>' requested by the login. The
/// login failed."), even though TLS SNI and the TDS LOGIN7 `ServerName` field
/// both already carry the correct host.
///
/// SSMS, sqlcmd and the SQL ODBC/JDBC drivers work around this by appending
/// `@<short-server-name>` so the trailing segment names the real logical
/// server. We do the same, but only when:
///   * the endpoint is an Azure SQL Database gateway host (not a Managed
///     Instance, which would treat the suffix as part of the literal login), and
///   * the login already contains an `@` whose trailing segment is not already
///     the correct short server name (avoids double-suffixing and leaves
///     plain, working logins untouched).
pub fn azure_sql_login(server: &str, username: &str) -> String {
    if !is_azure_sql_db_gateway(server) {
        return username.to_string();
    }
    let Some(short) = server.split('.').next().filter(|s| !s.is_empty()) else {
        return username.to_string();
    };
    let needs_routing_suffix = username.contains('@')
        && !username
            .rsplit('@')
            .next()
            .unwrap_or_default()
            .eq_ignore_ascii_case(short);
    if needs_routing_suffix {
        format!("{username}@{short}")
    } else {
        username.to_string()
    }
}

/// Resolves the password for a SQL login through the shared
/// [`sqlly_core::secret_resolver::resolve_secret`] boundary (`InMemory` carries
/// the value; `Environment` reads an env var; `MacOsKeychain` reads the OS
/// keyring; missing secrets error).
fn resolve_secret(secret_ref: &sqlly_core::SecretRef) -> StudioResult<String> {
    sqlly_core::secret_resolver::resolve_secret(secret_ref)
}

/// Looks up the cached Microsoft Entra access token for `server`, preferring a
/// server-scoped variable (`SQLLY_ENTRA_TOKEN_<host>`, with non-alphanumeric
/// characters folded to `_` and upper-cased) over the generic
/// `SQLLY_ENTRA_ACCESS_TOKEN`. Legacy `OSXQL_*` names remain supported.
fn entra_access_token(server: &str) -> StudioResult<String> {
    let scoped_key = format!(
        "SQLLY_ENTRA_TOKEN_{}",
        server
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            })
            .collect::<String>()
    );
    let legacy_scoped_key = scoped_key.replacen("SQLLY_", "OSXQL_", 1);
    std::env::var(&scoped_key)
        .or_else(|_| std::env::var(&legacy_scoped_key))
        .or_else(|_| std::env::var("SQLLY_ENTRA_ACCESS_TOKEN"))
        .or_else(|_| std::env::var("OSXQL_ENTRA_ACCESS_TOKEN"))
        .map_err(|_| {
            StudioError::Authentication(format!(
                "missing Microsoft Entra access token; set {scoped_key} or SQLLY_ENTRA_ACCESS_TOKEN"
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use sqlly_core::{SecretProvider, SecretRef};

    #[test]
    fn only_a_connect_waits_for_a_paused_database() {
        let secs = std::time::Duration::from_secs;
        assert!(ColdStart::Wait.tries_again(secs(15), secs(1)));
        assert!(ColdStart::Wait.tries_again(secs(120), secs(90)));
        assert!(!ColdStart::Wait.tries_again(secs(15), secs(55)));
        assert!(!ColdStart::GiveUp.tries_again(secs(15), secs(0)));
        assert!(!ColdStart::GiveUp.tries_again(secs(120), secs(0)));
    }

    #[test]
    fn strict_encryption_needs_encryption_to_be_on() {
        let mut profile = ConnectionProfile::azure_sql_entra_browser("A", "h.example", "db");
        profile.encrypt = true;
        assert_eq!(encryption_level(&profile), EncryptionLevel::Required);
        profile.tls_direct = true;
        assert_eq!(encryption_level(&profile), EncryptionLevel::Strict);
        profile.encrypt = false;
        assert_eq!(encryption_level(&profile), EncryptionLevel::Off);
    }

    #[test]
    fn fabric_login_errors_keep_the_server_text_and_say_what_is_known() {
        let host = "abc.datawarehouse.fabric.microsoft.com";
        let text = "Reason: Authentication was successful, but the database was not found, or you have insufficient permissions to connect to it.";
        let message = fabric_login_message(host, 18456, text).unwrap();
        assert_eq!(
            message.key(),
            Some("services.errors.fabric_database_not_found")
        );
        assert!(message.fallback().contains(text));
        // A plain refused login proves nothing about the database.
        assert!(fabric_login_message(host, 18456, "Login failed.").is_none());
        // Other servers keep their own text only.
        assert!(fabric_login_message("sql.example", 40613, "x").is_none());
        assert!(fabric_login_message(host, 40613, "x").is_some());
    }

    #[test]
    fn routing_is_followed_only_between_microsoft_sql_gateways() {
        let fabric = "abc-xyz.datawarehouse.fabric.microsoft.com";
        let profile = ConnectionProfile::azure_sql_entra_browser("W", fabric, "W");
        let redirect = "ring1.worker.datawarehouse.fabric.microsoft.com";
        assert!(routing_allowed(&profile, fabric, 1433, redirect));
        assert!(routing_allowed(
            &ConnectionProfile::azure_sql_entra_browser("A", "srv.database.windows.net", "db"),
            "srv.database.windows.net",
            1433,
            "tr1.eastus1-a.worker.database.windows.net",
        ));
        // Never to a host outside the Microsoft SQL gateways.
        assert!(!routing_allowed(&profile, fabric, 1433, "evil.example"));
        assert!(!routing_allowed(
            &profile,
            fabric,
            1433,
            "x.fabric.microsoft.com.evil.example"
        ));
        assert!(!routing_allowed(
            &profile,
            fabric,
            1433,
            "fabric.microsoft.com"
        ));
        // Not through a tunnel or proxy (the socket went elsewhere).
        assert!(!routing_allowed(&profile, "127.0.0.1", 50123, redirect));
        // Not from an on-premises server.
        let onprem = ConnectionProfile::azure_sql_entra_browser("P", "sql01.corp.local", "db");
        assert!(!routing_allowed(
            &onprem,
            "sql01.corp.local",
            1433,
            redirect
        ));
    }

    #[test]
    fn fabric_routing_target_names_an_instance_after_the_host() {
        // As a real Fabric SQL analytics endpoint answered on 2026-12-11.
        let fabric = "abc-xyz.datawarehouse.fabric.microsoft.com";
        let profile = ConnectionProfile::azure_sql_entra_browser("W", fabric, "W");
        let target = r"41c1e05d.pbidedicated.windows.net\ABC-XYZ-dw";
        assert_eq!(routing_host(target), "41c1e05d.pbidedicated.windows.net");
        assert!(routing_allowed(
            &profile,
            fabric,
            1433,
            routing_host(target)
        ));
        assert_eq!(
            routing_host("tr1.eastus1-a.worker.database.windows.net"),
            "tr1.eastus1-a.worker.database.windows.net"
        );
        // The instance never stands in for the host.
        assert!(!routing_allowed(
            &profile,
            fabric,
            1433,
            routing_host(r"evil.example\x.pbidedicated.windows.net")
        ));
    }

    /// What rustls really reports when a server answers our ClientHello with
    /// a TLS 1.0 ServerHello, wrapped the way tokio-rustls hands it to
    /// tiberius (an `io::Error` carrying the rustls error).
    fn tls10_server_hello_error() -> tiberius::error::Error {
        use std::io::Write as _;
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from("legacy.example.test").unwrap();
        let mut conn = rustls::ClientConnection::new(std::sync::Arc::new(config), name).unwrap();
        let mut client_hello = Vec::new();
        conn.write_tls(&mut client_hello).unwrap();
        // ServerHello choosing TLS 1.0 (0x0301): what an unpatched SQL
        // Server 2008 R2 / 2012 / 2014 sends back.
        let mut body = vec![0x03, 0x01];
        body.extend_from_slice(&[0x11; 32]); // random
        body.push(0); // session id length
        body.extend_from_slice(&[0x00, 0x2f]); // TLS_RSA_WITH_AES_128_CBC_SHA
        body.push(0); // null compression
        let mut handshake = vec![0x02, 0, 0, body.len() as u8];
        handshake.extend_from_slice(&body);
        let mut record = vec![0x16, 0x03, 0x01, 0, handshake.len() as u8];
        record.extend_from_slice(&handshake);
        let mut incoming: &[u8] = &record;
        conn.read_tls(&mut incoming).unwrap();
        let err = conn
            .process_new_packets()
            .expect_err("a TLS 1.0 ServerHello must be refused");
        let mut sink = Vec::new();
        let _ = sink.write_all(b"");
        tiberius::error::Error::from(std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    }

    #[test]
    fn a_tls10_only_server_gets_the_legacy_tls_message() {
        let err = tls10_server_hello_error();
        assert!(is_legacy_tls_only(&err), "{err}");
        let mapped = login_error("sql2008.example.test", err);
        let StudioError::ConnectionMessage(message) = &mapped else {
            panic!("expected a keyed connection message, got {mapped:?}");
        };
        assert_eq!(message.key(), Some("services.errors.sql_server_legacy_tls"));
        let text = message.fallback();
        assert!(text.contains("sql2008.example.test"), "{text}");
        assert!(text.contains("TLS 1.0 or 1.1"), "{text}");
        assert!(text.contains("TLS 1.2"), "{text}");
        assert!(text.contains("2008 R2"), "{text}");
        assert!(text.contains("Encrypt"), "{text}");
    }

    #[test]
    fn a_protocol_version_alert_from_the_server_gets_the_legacy_tls_message() {
        let err = tiberius::error::Error::from(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::AlertReceived(rustls::AlertDescription::ProtocolVersion),
        ));
        assert!(is_legacy_tls_only(&err), "{err}");
        assert!(matches!(
            login_error("db", err),
            StudioError::ConnectionMessage(_)
        ));
    }

    #[test]
    fn only_a_refused_login_reads_the_secret_again() {
        assert!(is_refused_login(18456));
        // Cannot open database, and the Azure firewall: the password was fine.
        assert!(!is_refused_login(4060));
        assert!(!is_refused_login(40615));
    }

    #[test]
    fn other_tls_and_login_failures_keep_their_own_text() {
        for err in [
            tiberius::error::Error::from(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                rustls::Error::AlertReceived(rustls::AlertDescription::HandshakeFailure),
            )),
            tiberius::error::Error::from(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "connection reset by peer",
            )),
            tiberius::error::Error::Tls("the server's certificate was rejected".into()),
        ] {
            assert!(!is_legacy_tls_only(&err), "{err}");
            let text = err.to_string();
            match login_error("db", err) {
                StudioError::Connection(message) => assert_eq!(message, text),
                other => panic!("expected the raw connection error, got {other:?}"),
            }
        }
    }

    fn profile() -> ConnectionProfile {
        ConnectionProfile::sql_login(
            "local",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "password".to_string(),
            },
        )
    }

    fn config_for(profile: &ConnectionProfile) -> StudioResult<Config> {
        config_from_profile(profile)
    }

    #[test]
    fn sql_login_in_memory_secret_builds_sql_server_auth() {
        let config = config_for(&profile()).expect("config builds");
        assert_eq!(config.get_addr(), "localhost:1433");
        assert_eq!(config.get_packet_size(), Some(32767));
    }

    /// Through an SSH tunnel or proxy the socket goes to the local end of the
    /// tunnel, but TLS (certificate name) and the login (LOGIN7 server name,
    /// Azure gateway routing) must see the server's own name.
    #[test]
    fn tunneled_config_names_the_server_not_the_tunnel() {
        let mut profile = profile();
        profile.server = "db.internal".to_string();
        let config = config_from_profile(&profile).expect("config builds");
        assert_eq!(config.get_addr(), format!("db.internal:{}", profile.port));
        assert_eq!(dial_address("127.0.0.1", 40001), "127.0.0.1:40001");
    }

    #[test]
    fn config_trims_endpoint_before_addressing() {
        let mut profile = profile();
        profile.server = "\tsql-contoso-prod.database.windows.net\r\n".to_string();
        profile.database = Some(" contoso\n".to_string());

        let config = config_for(&profile).expect("config builds");

        assert_eq!(
            config.get_addr(),
            "sql-contoso-prod.database.windows.net:1433"
        );
    }

    #[test]
    fn config_rejects_empty_server_after_trim() {
        let mut profile = profile();
        profile.server = " \r\n".to_string();

        let err = config_for(&profile).unwrap_err();

        match err {
            StudioError::InvalidProfile(msg) => assert_eq!(msg, "server is required"),
            other => panic!("expected InvalidProfile error, got {other:?}"),
        }
    }

    #[test]
    fn unresolved_hostname_has_an_actionable_message() {
        assert_eq!(
            connection_error_message(
                "missing.database.windows.net",
                "failed to lookup address information: nodename nor servname provided, or not known",
            ),
            "We couldn't find the hostname \"missing.database.windows.net\". Make sure you entered it correctly."
        );
    }

    #[test]
    fn other_connection_errors_keep_their_detail() {
        assert_eq!(
            connection_error_message("server.example", "Connection refused (os error 61)"),
            "Connection refused (os error 61)"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn no_route_to_host_explains_local_network_privacy() {
        let text = connection_error_message("192.168.1.50", "No route to host (os error 65)");
        assert!(text.contains("Local Network"), "{text}");
    }

    #[test]
    fn entra_auth_uses_cached_access_token_from_env() {
        // Server-scoped variable name derived from the host.
        let server = "entratest.database.windows.net";
        let scoped = "SQLLY_ENTRA_TOKEN_ENTRATEST_DATABASE_WINDOWS_NET";
        let mut env = sqlly_testkit::EnvGuard::acquire();
        env.set(scoped, "fake-jwt-token");
        let profile = ConnectionProfile::azure_sql_entra_browser("azure", server, "sales");
        let config = config_for(&profile);
        drop(env);
        assert!(
            config.is_ok(),
            "entra config should build with cached token"
        );
    }

    #[test]
    fn entra_auth_uses_runtime_access_token_without_env() {
        let mut profile = ConnectionProfile::azure_sql_entra_browser(
            "azure",
            "runtime-token.database.windows.net",
            "sales",
        );
        profile.runtime_entra_access_token = Some("fake-runtime-token".to_string());

        let config = config_for(&profile);

        assert!(
            config.is_ok(),
            "entra config should build with runtime token"
        );
    }

    #[test]
    fn entra_auth_without_token_reports_actionable_error() {
        // Use a host whose scoped var and the generic var are both unset.
        let profile =
            ConnectionProfile::azure_sql_entra_device_code("azure", "no-token-host-xyz", "sales");
        // Ensure the generic fallback is absent for this assertion.
        let had_generic = std::env::var("SQLLY_ENTRA_ACCESS_TOKEN").is_ok()
            || std::env::var("OSXQL_ENTRA_ACCESS_TOKEN").is_ok();
        if !had_generic {
            let err = config_for(&profile).unwrap_err();
            match err {
                StudioError::Authentication(msg) => {
                    assert!(msg.contains("Entra access token"), "msg: {msg}");
                }
                other => panic!("expected Authentication error, got {other:?}"),
            }
        }
    }

    #[test]
    fn integrated_auth_reports_actionable_error() {
        let mut profile = profile();
        profile.authentication = AuthenticationType::Integrated;
        let err = config_for(&profile).unwrap_err();
        match err {
            StudioError::Authentication(msg) => {
                assert!(msg.contains("integrated authentication"), "msg: {msg}");
            }
            other => panic!("expected Authentication error, got {other:?}"),
        }
    }

    // --- Azure SQL Database gateway login routing (error 40532) ---------------

    #[test]
    fn azure_login_appends_short_server_when_username_contains_at() {
        // The reported failure: an `@`-bearing login is misrouted by the gateway
        // to the domain after the `@`. Appending `@<short-server>` fixes routing.
        assert_eq!(
            azure_sql_login("sql-contoso-prod.database.windows.net", "dba@contoso.com"),
            "dba@contoso.com@sql-contoso-prod"
        );
    }

    #[test]
    fn azure_login_leaves_plain_username_untouched() {
        // A login without `@` already routes via the LOGIN7 ServerName field;
        // we must not alter it (and risk regressing working connections).
        assert_eq!(
            azure_sql_login("sql-contoso-prod.database.windows.net", "contosoadmin"),
            "contosoadmin"
        );
    }

    #[test]
    fn azure_login_does_not_double_suffix_correct_routing() {
        // Already-correct `login@server` form (any case) is left as-is.
        assert_eq!(
            azure_sql_login(
                "sql-contoso-prod.database.windows.net",
                "dba@sql-contoso-prod"
            ),
            "dba@sql-contoso-prod"
        );
        assert_eq!(
            azure_sql_login(
                "sql-contoso-prod.database.windows.net",
                "dba@SQL-CONTOSO-PROD"
            ),
            "dba@SQL-CONTOSO-PROD"
        );
    }

    #[test]
    fn non_azure_host_never_rewrites_username() {
        // On-prem / container SQL Server keeps email-style logins verbatim.
        assert_eq!(
            azure_sql_login("localhost", "dba@contoso.com"),
            "dba@contoso.com"
        );
        assert_eq!(
            azure_sql_login("sql.internal.corp", "dba@contoso.com"),
            "dba@contoso.com"
        );
    }

    #[test]
    fn managed_instance_is_excluded_from_gateway_routing() {
        // Managed Instance (extra DNS-zone label) is a full engine that treats
        // the `@`-suffix as part of the literal login, so it must be untouched.
        assert!(!is_azure_sql_db_gateway(
            "myinst.a1b2c3d4e5f6.database.windows.net"
        ));
        assert_eq!(
            azure_sql_login(
                "myinst.a1b2c3d4e5f6.database.windows.net",
                "dba@contoso.com"
            ),
            "dba@contoso.com"
        );
    }

    #[test]
    fn gateway_detection_matches_only_single_label_db_hosts() {
        assert!(is_azure_sql_db_gateway(
            "sql-contoso-prod.database.windows.net"
        ));
        assert!(is_azure_sql_db_gateway(
            "SQL-CONTOSO-PROD.DATABASE.WINDOWS.NET"
        ));
        assert!(!is_azure_sql_db_gateway("localhost"));
        assert!(!is_azure_sql_db_gateway(".database.windows.net"));
        // The bare gateway suffix with an empty label is not a server.
        assert!(!is_azure_sql_db_gateway("database.windows.net"));
    }
}
