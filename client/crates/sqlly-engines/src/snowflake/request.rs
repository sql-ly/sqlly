//! What is sent: the account's address, request paths and JSON bodies. Pure,
//! so every byte a request carries can be tested without a connection.

use std::time::Duration;

use serde_json::{Map, Value, json};
use sqlly_core::warehouse::{WarehouseAuth, WarehouseSettings, is_warehouse_host};
use sqlly_core::{
    AuthenticationType, ConnectionProfile, DatabaseType, DisplayMessage, StudioError, StudioResult,
};

/// The longest a statement may run, which Snowflake also spells `0`.
const MAX_TIMEOUT_SECONDS: u64 = 604_800;

/// Whether secondary roles are active for the session (`USE SECONDARY ROLES`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecondaryRoles {
    All,
    None,
    Named(Vec<String>),
}

impl SecondaryRoles {
    pub fn as_parameter(&self) -> String {
        match self {
            Self::All => "ALL".to_string(),
            Self::None => "NONE".to_string(),
            Self::Named(roles) => roles
                .iter()
                .map(|role| format_secondary_role(role))
                .collect::<Vec<_>>()
                .join(", "),
        }
    }
}

fn format_secondary_role(role: &str) -> String {
    let plain = !role.is_empty()
        && role
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && role
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'_' | b'$'));
    if plain {
        role.to_string()
    } else {
        format!("\"{}\"", role.replace('"', "\"\""))
    }
}

/// Where statements run. Names are sent exactly as given: Snowflake matches
/// these fields case-sensitively, so a name from `SHOW` needs no quoting and
/// no case change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    pub database: Option<String>,
    pub schema: Option<String>,
    pub warehouse: Option<String>,
    pub role: Option<String>,
    pub secondary_roles: Option<SecondaryRoles>,
    pub query_tag: Option<String>,
}

fn filled(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

impl Context {
    pub fn from_profile(profile: &ConnectionProfile) -> Self {
        let database = filled(profile.database.as_deref());
        match &profile.warehouse {
            Some(WarehouseSettings::Snowflake(settings)) => Self {
                database,
                schema: filled(settings.schema.as_deref()),
                warehouse: filled(settings.warehouse.as_deref()),
                role: filled(settings.role.as_deref()),
                secondary_roles: None,
                query_tag: filled(settings.query_tag.as_deref()),
            },
            _ => Self {
                database,
                ..Self::default()
            },
        }
    }

    /// The same place without a warehouse, for catalog commands: they need
    /// none, so none is named.
    pub fn without_warehouse(&self) -> Self {
        Self {
            warehouse: None,
            ..self.clone()
        }
    }
}

/// The account host in `server`, accepting a pasted `https://…/` address.
pub fn account_host(server: &str) -> StudioResult<String> {
    let typed = server.trim();
    let host = typed
        .strip_prefix("https://")
        .unwrap_or(typed)
        .trim_end_matches('/');
    if is_warehouse_host(DatabaseType::Snowflake, host) {
        return Ok(host.to_ascii_lowercase());
    }
    Err(StudioError::InvalidProfileMessage(
        DisplayMessage::new(
            "services.snowflake.errors.not_an_account_address",
            format!(
                "\"{typed}\" is not a Snowflake account address. Use the form organization-account.snowflakecomputing.com."
            ),
        )
        .with_arg("server", typed),
    ))
}

/// The `X-Snowflake-Authorization-Token-Type` for the profile's token.
///
/// A pasted token does not say what it is. Snowflake's own OAuth tokens start
/// with `ver:`; external OAuth providers (Okta, Entra ID, PingFederate, etc.)
/// issue 3-segment JWTs starting with `eyJ`. Anything else is sent as a
/// programmatic access token.
pub fn token_type(profile: &ConnectionProfile, token: &str) -> &'static str {
    match &profile.authentication {
        AuthenticationType::Warehouse(WarehouseAuth::SnowflakeKeyPair { .. }) => "KEYPAIR_JWT",
        AuthenticationType::Warehouse(_) => "OAUTH",
        _ if is_oauth_token(token) => "OAUTH",
        _ => "PROGRAMMATIC_ACCESS_TOKEN",
    }
}

fn is_oauth_token(token: &str) -> bool {
    let trimmed = token.trim();
    if trimmed.starts_with("ver:") {
        return true;
    }
    looks_like_jwt(trimmed)
}

fn looks_like_jwt(token: &str) -> bool {
    if !token.starts_with("eyJ") {
        return false;
    }
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let is_b64url = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
    };
    is_b64url(header) && is_b64url(payload) && is_b64url(signature)
}

/// One statement or batch, with the id that makes sending it twice safe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    pub request_id: String,
    pub body: String,
}

impl Submission {
    /// `statements` is the exact number of statements in `text`. Snowflake
    /// refuses a request holding any other number, so text that SQLly and the
    /// server would split differently never runs.
    pub fn new(
        text: &str,
        statements: usize,
        context: &Context,
        timeout: Option<Duration>,
    ) -> Self {
        Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            body: submit_body(text, statements, context, timeout).to_string(),
        }
    }

    /// `retry` tells the server to look for an earlier copy of this request
    /// instead of running the statement again.
    pub fn path(&self, retry: bool) -> String {
        let retry = if retry { "&retry=true" } else { "" };
        format!(
            "/api/v2/statements?requestId={}&async=true{retry}",
            self.request_id
        )
    }
}

fn submit_body(
    text: &str,
    statements: usize,
    context: &Context,
    timeout: Option<Duration>,
) -> Value {
    let mut body = Map::new();
    body.insert("statement".to_string(), json!(text));
    if let Some(timeout) = timeout {
        let seconds = timeout.as_secs().clamp(1, MAX_TIMEOUT_SECONDS);
        body.insert("timeout".to_string(), json!(seconds));
    }
    for (name, value) in [
        ("database", &context.database),
        ("schema", &context.schema),
        ("warehouse", &context.warehouse),
        ("role", &context.role),
    ] {
        if let Some(value) = value {
            body.insert(name.to_string(), json!(value));
        }
    }
    let mut parameters = Map::new();
    if statements > 1 {
        parameters.insert(
            "MULTI_STATEMENT_COUNT".to_string(),
            json!(statements.to_string()),
        );
    }
    if let Some(tag) = context
        .query_tag
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        parameters.insert("QUERY_TAG".to_string(), json!(tag));
    }
    if let Some(secondary_roles) = &context.secondary_roles {
        parameters.insert(
            "USE_SECONDARY_ROLES".to_string(),
            json!(secondary_roles.as_parameter()),
        );
    }
    if !parameters.is_empty() {
        body.insert("parameters".to_string(), Value::Object(parameters));
    }
    Value::Object(body)
}

/// A statement handle that is safe in a path. It comes from the server, so a
/// broken reply must not steer the next request elsewhere.
fn checked(handle: &str) -> StudioResult<&str> {
    let plain = !handle.is_empty()
        && handle.len() <= 128
        && handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if plain {
        return Ok(handle);
    }
    Err(super::errors::unreadable("unexpected statement handle"))
}

pub fn status_path(handle: &str) -> StudioResult<String> {
    Ok(format!("/api/v2/statements/{}", checked(handle)?))
}

pub fn partition_path(handle: &str, partition: usize) -> StudioResult<String> {
    Ok(format!(
        "/api/v2/statements/{}?partition={partition}",
        checked(handle)?
    ))
}

pub fn cancel_path(handle: &str) -> StudioResult<String> {
    Ok(format!("/api/v2/statements/{}/cancel", checked(handle)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> Context {
        Context {
            database: Some("my Db".into()),
            schema: Some("S".into()),
            warehouse: Some("WH".into()),
            role: Some("R".into()),
            secondary_roles: None,
            query_tag: None,
        }
    }

    fn parsed(submission: &Submission) -> Value {
        serde_json::from_str(&submission.body).unwrap()
    }

    #[test]
    fn the_body_carries_the_whole_context_exactly() {
        let sent = Submission::new("SELECT 1", 1, &context(), Some(Duration::from_secs(60)));
        assert_eq!(
            parsed(&sent),
            json!({
                "statement": "SELECT 1", "timeout": 60,
                "database": "my Db", "schema": "S", "warehouse": "WH", "role": "R"
            })
        );
        let bare = Submission::new("SELECT 1", 1, &Context::default(), None);
        assert_eq!(parsed(&bare), json!({ "statement": "SELECT 1" }));
    }

    #[test]
    fn a_batch_states_how_many_statements_it_holds() {
        let sent = Submission::new("SELECT 1;\nSELECT 2", 2, &context(), None);
        assert_eq!(
            parsed(&sent)["parameters"],
            json!({ "MULTI_STATEMENT_COUNT": "2" })
        );
    }

    #[test]
    fn a_retry_keeps_the_request_id() {
        let sent = Submission::new("SELECT 1", 1, &Context::default(), None);
        let first = sent.path(false);
        assert!(first.contains(&sent.request_id) && !first.contains("retry"));
        assert_eq!(sent.path(true), format!("{first}&retry=true"));
    }

    #[test]
    fn handles_cannot_leave_their_path() {
        assert_eq!(
            partition_path("019c-ab", 3).unwrap(),
            "/api/v2/statements/019c-ab?partition=3"
        );
        for bad in ["", "../x", "a/b", "a?b", "a b", "a%2f"] {
            assert!(status_path(bad).is_err(), "{bad}");
            assert!(cancel_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_snowflake_hosts_are_accepted() {
        for good in [
            "org-acct.snowflakecomputing.com",
            " https://Org-Acct.snowflakecomputing.com/ ",
            "org-gov.snowflakecomputing.us",
        ] {
            assert!(account_host(good).is_ok(), "{good}");
        }
        assert_eq!(
            account_host(" https://Org-Acct.snowflakecomputing.com/ ").unwrap(),
            "org-acct.snowflakecomputing.com"
        );
        for bad in [
            "",
            "localhost",
            "http://a.snowflakecomputing.com",
            "a.snowflakecomputing.com.evil.test",
            "https://evil.test/a.snowflakecomputing.com",
        ] {
            assert!(account_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn query_tag_and_secondary_roles_ride_in_parameters() {
        let mut ctx = context();
        ctx.query_tag = Some("finops-team-a".into());
        ctx.secondary_roles = Some(SecondaryRoles::All);
        let single = Submission::new("SELECT 1", 1, &ctx, None);
        assert_eq!(
            parsed(&single)["parameters"],
            json!({
                "QUERY_TAG": "finops-team-a",
                "USE_SECONDARY_ROLES": "ALL",
            })
        );
        let batch = Submission::new("SELECT 1;\nSELECT 2", 2, &ctx, None);
        assert_eq!(
            parsed(&batch)["parameters"],
            json!({
                "MULTI_STATEMENT_COUNT": "2",
                "QUERY_TAG": "finops-team-a",
                "USE_SECONDARY_ROLES": "ALL",
            })
        );
        ctx.secondary_roles = Some(SecondaryRoles::Named(vec![
            "ANALYST".into(),
            "My Role".into(),
        ]));
        let named = Submission::new("SELECT 1", 1, &ctx, None);
        assert_eq!(
            parsed(&named)["parameters"]["USE_SECONDARY_ROLES"],
            json!("ANALYST, \"My Role\"")
        );
        ctx.query_tag = Some("   ".into());
        ctx.secondary_roles = None;
        let blank = Submission::new("SELECT 1", 1, &ctx, None);
        assert!(parsed(&blank).get("parameters").is_none());
    }

    #[test]
    fn token_type_detects_external_oauth_jwts_and_pats() {
        let mut profile = ConnectionProfile::sql_login(
            "t",
            "org-acct.snowflakecomputing.com",
            "",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.authentication = AuthenticationType::AuthToken {
            secret_ref: sqlly_core::SecretRef::empty_in_memory(),
        };
        assert_eq!(token_type(&profile, "ver:1-hint:abc"), "OAUTH");
        assert_eq!(
            token_type(
                &profile,
                "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c2VyIn0.sig_123-abc"
            ),
            "OAUTH"
        );
        assert_eq!(
            token_type(&profile, "pat_opaque_secret_value"),
            "PROGRAMMATIC_ACCESS_TOKEN"
        );
        assert_eq!(
            token_type(&profile, "eyJnotajwt"),
            "PROGRAMMATIC_ACCESS_TOKEN"
        );
        assert_eq!(
            token_type(&profile, "eyJ.a.b.c"),
            "PROGRAMMATIC_ACCESS_TOKEN"
        );
        profile.authentication = AuthenticationType::Warehouse(WarehouseAuth::SnowflakeKeyPair {
            username: "u".into(),
            key_path: std::path::PathBuf::from("k.p8"),
            passphrase_ref: sqlly_core::SecretRef::empty_in_memory(),
        });
        assert_eq!(token_type(&profile, "eyJ.a.b"), "KEYPAIR_JWT");
    }
}
