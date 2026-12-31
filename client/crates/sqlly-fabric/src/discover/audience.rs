//! Which token each Fabric service accepts, and what a token says about
//! itself. A token for the wrong audience is the usual reason a Fabric
//! connection fails with 401, so the check runs before the call.
//!
//! Claims are read for display and for this check only; the signature is not
//! verified, and no function here returns or prints the token.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};

/// A service with its own token audience.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Audience {
    FabricRest,
    /// Power BI REST and the XMLA endpoint.
    PowerBi,
    /// Warehouses, SQL analytics endpoints and SQL databases (TDS).
    Sql,
    /// OneLake files and table APIs.
    Storage,
    /// Eventhouses and KQL databases.
    Kusto,
    Arm,
    LogAnalytics,
}

impl Audience {
    pub const ALL: [Audience; 7] = [
        Audience::FabricRest,
        Audience::PowerBi,
        Audience::Sql,
        Audience::Storage,
        Audience::Kusto,
        Audience::Arm,
        Audience::LogAnalytics,
    ];

    /// The resource to ask Entra for.
    pub fn resource(self) -> &'static str {
        match self {
            Audience::FabricRest => "https://api.fabric.microsoft.com",
            Audience::PowerBi => "https://analysis.windows.net/powerbi/api",
            Audience::Sql => "https://database.windows.net",
            Audience::Storage => "https://storage.azure.com",
            Audience::Kusto => "https://kusto.kusto.windows.net",
            Audience::Arm => "https://management.azure.com",
            Audience::LogAnalytics => "https://api.loganalytics.io",
        }
    }

    /// Product name for messages.
    pub fn label(self) -> &'static str {
        match self {
            Audience::FabricRest => "Fabric REST API",
            Audience::PowerBi => "Power BI / XMLA",
            Audience::Sql => "SQL (TDS)",
            Audience::Storage => "OneLake",
            Audience::Kusto => "Eventhouse / KQL",
            Audience::Arm => "Azure Resource Manager",
            Audience::LogAnalytics => "Azure Monitor Logs",
        }
    }

    /// The service an `aud` claim, resource or scope belongs to. `None` when
    /// it is not one SQLLY knows.
    pub fn classify(value: &str) -> Option<Audience> {
        // A scope list: the first entry names the resource.
        let first = value.split_whitespace().next()?;
        let lower = first.to_ascii_lowercase();
        let lower = lower.trim_end_matches(".default").trim_end_matches('/');
        // Application IDs of the same first-party services, which v2 tokens
        // carry instead of the URL.
        match lower {
            "00000009-0000-0000-c000-000000000000" => return Some(Audience::PowerBi),
            "022907d3-0f1b-48f7-badc-1ba6abab6d66" => return Some(Audience::Sql),
            "e406a681-f3d4-42a8-90b6-c2b029497af1" => return Some(Audience::Storage),
            "2746ea77-4702-4b45-80ca-3c97e680e8b7" => return Some(Audience::Kusto),
            "ca7f3f0b-7d91-482c-8e09-c5d840d0eac5" => return Some(Audience::LogAnalytics),
            "797f4846-ba00-4fd7-ba43-dac1f8f63013" => return Some(Audience::Arm),
            _ => {}
        }
        let rest = lower.strip_prefix("https://")?;
        let host = rest.split('/').next().unwrap_or(rest);
        match host {
            "api.fabric.microsoft.com" => Some(Audience::FabricRest),
            "analysis.windows.net" => Some(Audience::PowerBi),
            "database.windows.net" => Some(Audience::Sql),
            "storage.azure.com" => Some(Audience::Storage),
            "management.azure.com" | "management.core.windows.net" => Some(Audience::Arm),
            "api.loganalytics.io" | "api.loganalytics.azure.com" => Some(Audience::LogAnalytics),
            h if h.ends_with(".kusto.windows.net")
                || h.ends_with(".kusto.fabric.microsoft.com")
                || h == "help.kusto.windows.net"
                || h == "api.kusto.windows.net" =>
            {
                Some(Audience::Kusto)
            }
            h if h.ends_with(".dfs.core.windows.net") || h.ends_with(".blob.core.windows.net") => {
                Some(Audience::Storage)
            }
            _ => None,
        }
    }

    /// Whether a token for `self` is accepted where `needed` is asked for.
    /// Fabric REST and Power BI are one application, so either token is let
    /// through and the service has the last word.
    pub fn serves(self, needed: Audience) -> bool {
        self == needed
            || matches!(
                (self, needed),
                (Audience::PowerBi, Audience::FabricRest)
                    | (Audience::FabricRest, Audience::PowerBi)
            )
    }
}

/// What an access token says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenClaims {
    pub audience: String,
    pub expires_at: DateTime<Utc>,
    pub tenant_id: Option<String>,
    /// Object ID of the user or service principal.
    pub object_id: Option<String>,
    /// Application the token was issued to.
    pub app_id: Option<String>,
    /// Sign-in name; absent for an application.
    pub username: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenProblem {
    /// Not a JSON Web Token, so its expiry and audience cannot be read.
    NotAJwt,
    NoExpiry,
    NoAudience,
}

impl TokenClaims {
    /// Reads `token`, with or without a leading `Bearer `.
    pub fn read(token: &str) -> Result<TokenClaims, TokenProblem> {
        let token = strip_bearer(token);
        let mut segments = token.split('.');
        let (Some(_), Some(payload), Some(_), None) = (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ) else {
            return Err(TokenProblem::NotAJwt);
        };
        let bytes = URL_SAFE_NO_PAD
            .decode(payload.trim_end_matches('='))
            .map_err(|_| TokenProblem::NotAJwt)?;
        let v: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| TokenProblem::NotAJwt)?;
        let text = |key: &str| {
            v.get(key)
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let expires_at = v
            .get("exp")
            .and_then(|x| x.as_i64())
            .and_then(|secs| DateTime::<Utc>::from_timestamp(secs, 0))
            .ok_or(TokenProblem::NoExpiry)?;
        Ok(TokenClaims {
            audience: text("aud").ok_or(TokenProblem::NoAudience)?,
            expires_at,
            tenant_id: text("tid"),
            object_id: text("oid"),
            app_id: text("appid").or_else(|| text("azp")),
            username: text("upn")
                .or_else(|| text("preferred_username"))
                .or_else(|| text("unique_name")),
        })
    }

    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now
    }

    /// `Some(service)` when this token is certain to be for a service other
    /// than the one `needed` (a scope or resource) names. An audience SQLLY
    /// does not know is not called wrong.
    pub fn wrong_audience(&self, needed: &str) -> Option<(Audience, Audience)> {
        let have = Audience::classify(&self.audience)?;
        let need = Audience::classify(needed)?;
        (!have.serves(need)).then_some((have, need))
    }
}

/// A pasted token without `Bearer`, quotes or surrounding space.
pub fn strip_bearer(token: &str) -> &str {
    let t = token.trim().trim_matches('"').trim();
    match t.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("bearer ") => t[7..].trim(),
        _ => t,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(payload: &str) -> String {
        format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(payload))
    }

    #[test]
    fn scopes_resources_and_app_ids_name_their_service() {
        for a in Audience::ALL {
            assert_eq!(Audience::classify(a.resource()), Some(a), "{a:?}");
            let scope = format!("{}/.default offline_access openid", a.resource());
            assert_eq!(Audience::classify(&scope), Some(a), "{a:?}");
        }
        // The double slash Azure SQL scopes are written with.
        assert_eq!(
            Audience::classify("https://database.windows.net//.default"),
            Some(Audience::Sql)
        );
        assert_eq!(
            Audience::classify("https://trd-x.z0.kusto.fabric.microsoft.com"),
            Some(Audience::Kusto)
        );
        assert_eq!(
            Audience::classify("00000009-0000-0000-c000-000000000000"),
            Some(Audience::PowerBi)
        );
        assert_eq!(Audience::classify("https://graph.microsoft.com"), None);
        assert_eq!(Audience::classify(""), None);
    }

    #[test]
    fn claims_are_read_with_or_without_the_bearer_word() {
        let t = token(
            r#"{"aud":"https://database.windows.net/","exp":1700000000,"tid":"T","oid":"O","upn":"dana@larkspur.example","appid":"A"}"#,
        );
        let claims = TokenClaims::read(&t).unwrap();
        assert_eq!(claims.username.as_deref(), Some("dana@larkspur.example"));
        assert_eq!(claims.expires_at.timestamp(), 1_700_000_000);
        assert_eq!(TokenClaims::read(&format!("Bearer {t}\n")).unwrap(), claims);
        assert!(claims.is_expired(DateTime::from_timestamp(1_700_000_000, 0).unwrap()));
        assert!(!claims.is_expired(DateTime::from_timestamp(1_699_999_999, 0).unwrap()));
    }

    #[test]
    fn only_a_certain_mismatch_is_reported() {
        let claims = |aud: &str| {
            TokenClaims::read(&token(&format!(r#"{{"aud":"{aud}","exp":1700000000}}"#))).unwrap()
        };
        assert_eq!(
            claims("https://api.fabric.microsoft.com")
                .wrong_audience("https://database.windows.net//.default"),
            Some((Audience::FabricRest, Audience::Sql))
        );
        assert_eq!(
            claims("https://analysis.windows.net/powerbi/api")
                .wrong_audience("https://api.fabric.microsoft.com/.default"),
            None
        );
        // A v2 Kusto token carries the application ID.
        assert_eq!(
            claims("2746ea77-4702-4b45-80ca-3c97e680e8b7")
                .wrong_audience("https://database.windows.net"),
            Some((Audience::Kusto, Audience::Sql))
        );
        // Not a service SQLLY knows: the service decides.
        assert_eq!(
            claims("https://example.com").wrong_audience("https://database.windows.net"),
            None
        );
    }

    #[test]
    fn text_that_is_not_a_token_is_refused() {
        assert_eq!(TokenClaims::read("hello"), Err(TokenProblem::NotAJwt));
        assert_eq!(TokenClaims::read("a.b.c"), Err(TokenProblem::NotAJwt));
        assert_eq!(
            TokenClaims::read(&token(r#"{"aud":"x"}"#)),
            Err(TokenProblem::NoExpiry)
        );
        assert_eq!(
            TokenClaims::read(&token(r#"{"exp":1}"#)),
            Err(TokenProblem::NoAudience)
        );
    }
}
