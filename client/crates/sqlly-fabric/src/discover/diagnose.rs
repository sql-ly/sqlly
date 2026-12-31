//! What a connection or sign-in error proves, and what it leaves open.
//!
//! A cause is reported only for text the service documents for it. Where one
//! message covers two situations, both are named and neither is picked.
//!
//! - <https://learn.microsoft.com/en-us/fabric/data-warehouse/connectivity>
//! - <https://learn.microsoft.com/en-us/azure/azure-sql/database/troubleshoot-common-errors-issues>
//! - <https://learn.microsoft.com/en-us/entra/identity-platform/reference-error-codes>

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
    /// Signed in, but the database name is wrong or not permitted.
    DatabaseMissingOrDenied,
    /// The endpoint refused the Entra token.
    TokenRefused,
    /// Error 40615; the client address when the message names it.
    Firewall(Option<String>),
    /// Error 40613: paused and starting, or busy with a change.
    DatabaseUnavailable,
    /// The service dropped the connection; error number.
    Dropped(u32),
    MarsUnsupported,
    HostNotFound,
    TimedOut,
    CertificateRefused,
    /// Failed before sign-in, while agreeing on encryption.
    PreLogin,
    MfaRequired,
    ConditionalAccess,
    ConsentRequired,
    SecretWrong,
    SecretExpired,
    AppNotInTenant,
    TenantNotFound,
    UserNotInTenant,
}

impl Cause {
    pub fn key(&self) -> &'static str {
        match self {
            Cause::DatabaseMissingOrDenied => "database_missing",
            Cause::TokenRefused => "token_refused",
            Cause::Firewall(_) => "firewall",
            Cause::DatabaseUnavailable => "database_unavailable",
            Cause::Dropped(_) => "dropped",
            Cause::MarsUnsupported => "mars",
            Cause::HostNotFound => "host_not_found",
            Cause::TimedOut => "timed_out",
            Cause::CertificateRefused => "certificate",
            Cause::PreLogin => "pre_login",
            Cause::MfaRequired => "mfa",
            Cause::ConditionalAccess => "conditional_access",
            Cause::ConsentRequired => "consent",
            Cause::SecretWrong => "secret_wrong",
            Cause::SecretExpired => "secret_expired",
            Cause::AppNotInTenant => "app_not_in_tenant",
            Cause::TenantNotFound => "tenant_not_found",
            Cause::UserNotInTenant => "user_not_in_tenant",
        }
    }

    /// English text for the command line and MCP; the app has its own
    /// translations under the same keys.
    pub fn text(&self) -> String {
        match self {
            Cause::DatabaseMissingOrDenied => "Sign-in worked. Either the database name is wrong or this account may not open it; the message is the same for both. Check the Initial Catalog, then ask for access to the item.".into(),
            Cause::TokenRefused => "The endpoint refused the Microsoft Entra token. Check that the token is for SQL (https://database.windows.net), that it has not expired, and that the account has access to the item.".into(),
            Cause::Firewall(Some(ip)) => format!("The server's firewall does not allow {ip}. For a Fabric SQL database, an administrator changes this in the workspace's or tenant's network settings; for Azure SQL, add a firewall rule."),
            Cause::Firewall(None) => "The server's firewall does not allow your address. For a Fabric SQL database, an administrator changes this in the workspace's or tenant's network settings; for Azure SQL, add a firewall rule.".into(),
            Cause::DatabaseUnavailable => "The database is not available right now. A SQL database that paused itself gives this error while it starts, and so does one that is being moved or scaled. Try again in a minute.".into(),
            Cause::Dropped(code) => format!("The service closed the connection (error {code}). Microsoft documents this as temporary. Reconnect and run the query again."),
            Cause::MarsUnsupported => "The connection asks for MultipleActiveResultSets, which Fabric SQL does not support. Remove it from the connection string.".into(),
            Cause::HostNotFound => "The server name could not be found. Check it for typing errors. If it is a private link address, it can only be found from the network with that private link.".into(),
            Cause::TimedOut => "No answer came in time. The message does not say why. Common reasons are a network that blocks outbound TCP port 1433 (allow the SQL and Power BI service tags; a host name alone is not enough) and a workspace that only accepts its private link.".into(),
            Cause::CertificateRefused => "The server's certificate was not accepted. Fabric's certificates are publicly trusted, so a proxy or firewall that inspects encrypted traffic may be replacing it.".into(),
            Cause::PreLogin => "The connection ended before sign-in, while agreeing on encryption. An old driver (ODBC 17 or earlier) and a device that inspects traffic on port 1433 can both cause this.".into(),
            Cause::MfaRequired => "This sign-in needs multifactor authentication. Use browser sign-in for this account; a service principal is not asked for it.".into(),
            Cause::ConditionalAccess => "A Conditional Access policy blocked the sign-in. An Entra administrator can see which one in the sign-in logs.".into(),
            Cause::ConsentRequired => "Nobody has approved this application for the service yet. An administrator can grant consent in Microsoft Entra.".into(),
            Cause::SecretWrong => "The client secret is wrong. Use the secret's Value, not its Secret ID.".into(),
            Cause::SecretExpired => "The client secret has expired. Create a new one in the app registration.".into(),
            Cause::AppNotInTenant => "The application was not found in this tenant. Check the client ID and the tenant ID.".into(),
            Cause::TenantNotFound => "The tenant was not found. Check the tenant ID or domain name.".into(),
            Cause::UserNotInTenant => "The account is not a member or guest of this tenant. Sign in to the tenant that owns the workspace, or ask to be invited.".into(),
        }
    }
}

/// Whether `code` stands on its own in `text`, not inside a longer number.
fn has_code(text: &str, code: &str) -> bool {
    text.match_indices(code).any(|(at, _)| {
        let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
        !digit(text[..at].chars().next_back()) && !digit(text[at + code.len()..].chars().next())
    })
}

/// The quoted client address in a 40615 message.
fn client_address(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let at = lower.find("ip address")? + "ip address".len();
    // ASCII lowercasing keeps byte positions.
    let rest = text.get(at..)?;
    let found: String = rest
        .chars()
        .skip_while(|c| !c.is_ascii_hexdigit())
        .take_while(|c| c.is_ascii_hexdigit() || *c == '.' || *c == ':')
        .collect();
    let found = found.trim_end_matches(['.', ':']);
    found
        .parse::<std::net::IpAddr>()
        .is_ok()
        .then(|| found.to_string())
}

/// The causes `text` proves, most specific first. Empty when it proves none.
pub fn diagnose(text: &str) -> Vec<Cause> {
    let lower = text.to_ascii_lowercase();
    let has = |s: &str| lower.contains(s);
    let mut out = Vec::new();

    for (code, cause) in [
        ("aadsts50076", Cause::MfaRequired),
        ("aadsts50079", Cause::MfaRequired),
        ("aadsts53003", Cause::ConditionalAccess),
        ("aadsts65001", Cause::ConsentRequired),
        ("aadsts7000215", Cause::SecretWrong),
        ("aadsts7000222", Cause::SecretExpired),
        ("aadsts700016", Cause::AppNotInTenant),
        ("aadsts90002", Cause::TenantNotFound),
        ("aadsts50020", Cause::UserNotInTenant),
    ] {
        if has_code(&lower, code) && !out.contains(&cause) {
            out.push(cause);
        }
    }

    if has("authentication was successful, but the database was not found") {
        out.push(Cause::DatabaseMissingOrDenied);
    } else if has("login failed for user '<token-identified principal>'") {
        out.push(Cause::TokenRefused);
    }
    if has_code(&lower, "40615") || has("is not allowed to access the server") {
        out.push(Cause::Firewall(client_address(text)));
    }
    if has_code(&lower, "40613") || (has("is not currently available") && has("database")) {
        out.push(Cause::DatabaseUnavailable);
    }
    for code in [24804u32, 6005, 6008, 40197] {
        // Short numbers turn up in ports and ticks; ask for the word too.
        if has_code(&lower, &code.to_string()) && (code > 9999 || has("error")) {
            out.push(Cause::Dropped(code));
        }
    }
    if has("multipleactiveresultsets") || has("mars is not supported") {
        out.push(Cause::MarsUnsupported);
    }
    if has("couldn't find the hostname")
        || has("failed to lookup address")
        || has("no such host is known")
        || has("name or service not known")
        || has("nodename nor servname")
    {
        out.push(Cause::HostNotFound);
    }
    if has("pre-login handshake") || has("prelogin") {
        out.push(Cause::PreLogin);
    } else if has("certificate") && (has("reject") || has("not trusted") || has("invalid peer")) {
        out.push(Cause::CertificateRefused);
    }
    if out.is_empty() && (has("timed out") || has("timeout expired")) {
        out.push(Cause::TimedOut);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_database_and_a_refused_token_are_different() {
        let both = "Login failed for user '<token-identified principal>'. Reason: Authentication was successful, but the database was not found, or you have insufficient permissions to connect to it.";
        assert_eq!(diagnose(both), [Cause::DatabaseMissingOrDenied]);
        assert_eq!(
            diagnose("Login failed for user '<token-identified principal>'."),
            [Cause::TokenRefused]
        );
    }

    #[test]
    fn the_firewall_message_names_the_address() {
        let text = "Cannot open server 'x' requested by the login. Client with IP address '203.0.113.9' is not allowed to access the server.";
        assert_eq!(
            diagnose(text),
            [Cause::Firewall(Some("203.0.113.9".into()))]
        );
        assert_eq!(diagnose("Error 40615"), [Cause::Firewall(None)]);
    }

    #[test]
    fn paused_and_dropped_connections_are_temporary() {
        assert_eq!(
            diagnose(
                "Database 'x' on server 'y' is not currently available. Please retry the connection later."
            ),
            [Cause::DatabaseUnavailable]
        );
        assert_eq!(diagnose("Msg 24804, Level 16"), [Cause::Dropped(24804)]);
        assert_eq!(diagnose("listening on 6005"), []);
        assert_eq!(diagnose("Error 6005"), [Cause::Dropped(6005)]);
    }

    #[test]
    fn numbers_inside_longer_numbers_do_not_count() {
        assert_eq!(diagnose("request 1406135"), []);
        assert_eq!(
            diagnose("AADSTS7000215: Invalid client secret"),
            [Cause::SecretWrong]
        );
        // 700016 is a prefix of nothing here, and 7000222 is not 7000215.
        assert_eq!(diagnose("AADSTS7000222"), [Cause::SecretExpired]);
        assert_eq!(diagnose("AADSTS700016"), [Cause::AppNotInTenant]);
    }

    #[test]
    fn a_timeout_is_only_named_when_nothing_better_is_known() {
        assert_eq!(
            diagnose("connection timed out after 15s"),
            [Cause::TimedOut]
        );
        assert_eq!(
            diagnose("Error 40613; timed out"),
            [Cause::DatabaseUnavailable]
        );
        assert_eq!(diagnose("something else"), []);
    }
}
