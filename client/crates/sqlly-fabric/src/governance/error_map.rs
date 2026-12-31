//! "Why was this refused?": what a Fabric error says about its cause, and
//! which tenant settings are worth checking.
//!
//! Microsoft documents that `errorCode` values are stable and that messages
//! are not to be parsed, so only codes and the address called are used. A
//! cause is [`Confidence::Documented`] when Microsoft's reference describes
//! the code. Only one documented code names a tenant switch
//! (`TenantSwitchDisabled`); every other link to a setting is worded as a
//! possibility.
//!
//! Codes: <https://learn.microsoft.com/en-us/rest/api/fabric/articles/get-started/fabric-api-troubleshooting>
//! Setting titles: <https://learn.microsoft.com/en-us/fabric/admin/tenant-settings-index>

use serde_json::Value;

use super::tenant::{SwitchState, TenantSwitch};
use crate::rest::{HttpReply, json_str, non_empty};

/// What a refused request carried. `url` is only used to tell which area of
/// Fabric it was for; it is never sent anywhere.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServiceError {
    pub status: Option<u16>,
    pub code: Option<String>,
    pub message: String,
    pub request_id: Option<String>,
    pub url: Option<String>,
}

/// Longest pasted text that is looked at.
const MAX_PASTE: usize = 64 * 1024;

impl ServiceError {
    pub fn from_reply(reply: &HttpReply, url: &str) -> Self {
        let mut error = Self::from_json(&reply.body).unwrap_or_default();
        error.status = Some(reply.status);
        error.url = Some(url.to_string());
        if error.code.is_none() {
            // Power BI hosts name the cause in a header.
            error.code = non_empty(reply.header("X-PowerBI-Error-Info").map(str::to_string));
        }
        if error.request_id.is_none() {
            error.request_id = non_empty(reply.header("RequestId").map(str::to_string));
        }
        error
    }

    fn from_json(text: &str) -> Option<Self> {
        let root: Value = serde_json::from_str(text).ok()?;
        root.as_object()?;
        let nested = root.get("error");
        let field = |top: &str, inner: &str| {
            non_empty(json_str(&root, top))
                .or_else(|| non_empty(nested.and_then(|e| json_str(e, inner))))
        };
        Some(Self {
            status: None,
            code: field("errorCode", "code"),
            message: field("message", "message").unwrap_or_default(),
            request_id: field("requestId", "requestId"),
            url: None,
        })
    }

    /// Reads an error a person pasted: the JSON body, or a line such as
    /// `HTTP 403 (InsufficientPrivileges): …`. `None` when it holds neither
    /// a code nor a status.
    pub fn parse(text: &str) -> Option<Self> {
        let end = text
            .char_indices()
            .map(|(ix, c)| ix + c.len_utf8())
            .take_while(|end| *end <= MAX_PASTE)
            .last()
            .unwrap_or(0);
        let text = text[..end].trim();
        if text.is_empty() {
            return None;
        }
        let json = text
            .find('{')
            .zip(text.rfind('}'))
            .filter(|(a, b)| a < b)
            .and_then(|(a, b)| Self::from_json(&text[a..=b]));
        let mut error = json.unwrap_or_else(|| Self {
            message: text.to_string(),
            ..Self::default()
        });
        let words: Vec<&str> = text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty())
            .collect();
        if error.code.is_none() {
            error.code = words
                .iter()
                .find(|w| KNOWN_CODES.iter().any(|k| k.eq_ignore_ascii_case(w)))
                .map(|w| w.to_string());
        }
        // A number counts as a status only next to a word that says so.
        error.status = words.windows(2).find_map(|pair| {
            let named = ["http", "status", "statuscode", "code"]
                .iter()
                .any(|k| pair[0].eq_ignore_ascii_case(k));
            pair[1]
                .parse::<u16>()
                .ok()
                .filter(|n| named && (400..600).contains(n))
        });
        error.url = text
            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
            .find(|w| w.starts_with("https://"))
            .map(str::to_string);
        (error.code.is_some() || error.status.is_some()).then_some(error)
    }

    fn is_admin_call(&self) -> bool {
        self.url.as_deref().is_some_and(|u| u.contains("/admin/"))
    }

    fn mentions(&self, needle: &str) -> bool {
        self.url
            .as_deref()
            .is_some_and(|u| u.to_ascii_lowercase().contains(needle))
    }
}

const KNOWN_CODES: [&str; 14] = [
    "TenantSwitchDisabled",
    "FeatureNotAvailable",
    "PrincipalTypeNotSupported",
    "InsufficientPrivileges",
    "InsufficientWorkspaceRole",
    "InsufficientScopes",
    "TokenExpired",
    "RequestBlocked",
    "CapacityLimitExceeded",
    "WorkspaceNotFound",
    "EntityNotFound",
    "ItemNotFound",
    "PowerBIFeatureDisabled",
    "ServicePrincipalIsNotAllowedByTenantAdminSwitch",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Confidence {
    /// Microsoft's reference describes this code.
    Documented,
    /// The code's own name says so; the reference does not list it.
    NamedByCode,
    /// Nothing in the reply says so. Worth checking, no more.
    Possible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cause {
    /// A Fabric administrator turned a feature off.
    TenantSwitchOff,
    /// A tenant setting does not let service principals make this call.
    ServicePrincipalsBlocked,
    /// The feature is not offered here: region, capacity, licence or tenant.
    FeatureUnavailable,
    /// The caller lacks a role or permission. Not a tenant setting.
    MissingPermission,
    /// The admin APIs answer Fabric administrators only.
    NotAnAdministrator,
    /// The app was not granted the scope. Not a tenant setting.
    MissingScope,
    SignInExpired,
    /// This kind of identity cannot make the call.
    IdentityNotSupported,
    NotFoundOrHidden,
    TooManyRequests,
    CapacityExhausted,
    /// The reply gives no cause this can name.
    Unknown,
}

/// Tenant settings by their documented titles.
pub mod settings {
    pub const SP_PUBLIC_APIS: &str = "Service principals can call Fabric public APIs";
    pub const SP_READ_ADMIN: &str = "Service principals can access read-only admin APIs";
    pub const SP_CREATE: &str =
        "Service principals can create workspaces, connections, and deployment pipelines";
    pub const CREATE_ITEMS: &str = "Users can create Fabric items";
    pub const ITEM_RECOVERY: &str = "Fabric item recovery";
    pub const ONELAKE_EXTERNAL: &str =
        "Users can access data stored in OneLake with apps external to Fabric";
    pub const GIT_SYNC: &str = "Users can synchronize workspace items with their Git repositories";
    pub const GIT_HUB: &str = "Users can sync workspace items with GitHub repositories";
    pub const COPILOT: &str = "Users can use Copilot and other features powered by Azure OpenAI";
    pub const EXTERNAL_SHARING: &str = "External data sharing";
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnosis {
    pub cause: Cause,
    pub confidence: Confidence,
    /// Settings worth checking, by title. Always possibilities: no code
    /// names the setting itself.
    pub settings: Vec<SettingCheck>,
}

/// A setting to check, with its state when the tenant's settings were read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingCheck {
    pub title: &'static str,
    /// `None` when the settings were not read or the title is not listed.
    pub state: Option<SwitchState>,
}

/// What `error` says about its cause. `switches` are the tenant's settings
/// when an administrator could read them.
pub fn diagnose(error: &ServiceError, switches: Option<&[TenantSwitch]>) -> Diagnosis {
    use Confidence::{Documented, NamedByCode, Possible};
    let code = error.code.as_deref().unwrap_or_default();
    let is = |known: &str| code.eq_ignore_ascii_case(known);
    let (cause, confidence, titles): (Cause, Confidence, Vec<&'static str>) =
        if is("TenantSwitchDisabled") {
            // The reference describes it for deleting items, where the
            // feature is soft delete.
            let mut titles = area_settings(error);
            titles.push(settings::ITEM_RECOVERY);
            (Cause::TenantSwitchOff, Documented, titles)
        } else if is("ServicePrincipalIsNotAllowedByTenantAdminSwitch") {
            let titles = if error.is_admin_call() {
                vec![settings::SP_READ_ADMIN, settings::SP_PUBLIC_APIS]
            } else {
                vec![settings::SP_PUBLIC_APIS]
            };
            (Cause::ServicePrincipalsBlocked, NamedByCode, titles)
        } else if is("PowerBIFeatureDisabled") {
            (Cause::TenantSwitchOff, NamedByCode, area_settings(error))
        } else if is("FeatureNotAvailable") {
            let mut titles = area_settings(error);
            titles.push(settings::CREATE_ITEMS);
            (Cause::FeatureUnavailable, Documented, titles)
        } else if is("PrincipalTypeNotSupported") {
            (Cause::IdentityNotSupported, Documented, Vec::new())
        } else if is("InsufficientScopes") {
            (Cause::MissingScope, Documented, Vec::new())
        } else if is("TokenExpired") {
            (Cause::SignInExpired, Documented, Vec::new())
        } else if is("RequestBlocked") {
            (Cause::TooManyRequests, Documented, Vec::new())
        } else if is("CapacityLimitExceeded") {
            (Cause::CapacityExhausted, Documented, Vec::new())
        } else if is("WorkspaceNotFound") || is("EntityNotFound") || is("ItemNotFound") {
            (Cause::NotFoundOrHidden, Documented, Vec::new())
        } else if error.is_admin_call() && matches!(error.status, Some(401 | 403)) {
            // Every admin endpoint's page asks for a Fabric administrator;
            // service principals also need their own setting.
            (
                Cause::NotAnAdministrator,
                Documented,
                vec![settings::SP_READ_ADMIN],
            )
        } else if is("InsufficientPrivileges") || is("InsufficientWorkspaceRole") {
            (Cause::MissingPermission, Documented, Vec::new())
        } else if error.status == Some(403) {
            (Cause::MissingPermission, Possible, area_settings(error))
        } else if error.status == Some(429) {
            (Cause::TooManyRequests, Possible, Vec::new())
        } else if error.status == Some(404) {
            (Cause::NotFoundOrHidden, Possible, Vec::new())
        } else {
            (Cause::Unknown, Possible, area_settings(error))
        };
    let mut seen = Vec::new();
    for title in titles {
        if !seen.contains(&title) {
            seen.push(title);
        }
    }
    Diagnosis {
        cause,
        confidence,
        settings: seen
            .into_iter()
            .map(|title| SettingCheck {
                title,
                state: switches.and_then(|all| {
                    all.iter()
                        .find(|s| s.has_title(title))
                        .map(|s| s.state.clone())
                }),
            })
            .collect(),
    }
}

/// Settings that govern the area a request was for, judged by its address.
fn area_settings(error: &ServiceError) -> Vec<&'static str> {
    let mut out = Vec::new();
    if error.mentions("onelake.") {
        out.push(settings::ONELAKE_EXTERNAL);
    }
    if error.mentions("/git/") {
        out.push(settings::GIT_SYNC);
        out.push(settings::GIT_HUB);
    }
    if error.mentions("copilot") || error.mentions("openai") || error.mentions("dataagents") {
        out.push(settings::COPILOT);
    }
    if error.mentions("externaldatashares") {
        out.push(settings::EXTERNAL_SHARING);
    }
    if ["/connections", "/deploymentpipelines"]
        .iter()
        .any(|p| error.mentions(p))
    {
        out.push(settings::SP_CREATE);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coded(code: &str) -> ServiceError {
        ServiceError {
            status: Some(403),
            code: Some(code.into()),
            ..ServiceError::default()
        }
    }

    #[test]
    fn a_missing_role_is_never_blamed_on_a_tenant_setting() {
        for code in [
            "InsufficientPrivileges",
            "InsufficientWorkspaceRole",
            "InsufficientScopes",
        ] {
            let d = diagnose(&coded(code), None);
            assert_eq!(d.confidence, Confidence::Documented, "{code}");
            assert!(d.settings.is_empty(), "{code}");
        }
    }

    #[test]
    fn a_bare_403_is_only_a_possibility() {
        let d = diagnose(
            &ServiceError {
                status: Some(403),
                url: Some("https://onelake.dfs.fabric.microsoft.com/ws/lh".into()),
                ..ServiceError::default()
            },
            None,
        );
        assert_eq!(d.confidence, Confidence::Possible);
        assert_eq!(d.settings[0].title, settings::ONELAKE_EXTERNAL);
        assert_eq!(d.settings[0].state, None);
    }

    #[test]
    fn the_documented_switch_code_shows_the_settings_state() {
        let switches = vec![TenantSwitch {
            title: "Fabric item recovery".into(),
            state: SwitchState::Off,
            ..TenantSwitch::default()
        }];
        let d = diagnose(&coded("tenantswitchdisabled"), Some(&switches));
        assert_eq!(d.cause, Cause::TenantSwitchOff);
        assert_eq!(d.confidence, Confidence::Documented);
        assert_eq!(d.settings[0].state, Some(SwitchState::Off));
    }

    #[test]
    fn an_admin_call_refusal_names_the_administrator_role() {
        let mut e = coded("InsufficientPrivileges");
        e.url = Some("https://api.fabric.microsoft.com/v1/admin/tenantsettings".into());
        assert_eq!(diagnose(&e, None).cause, Cause::NotAnAdministrator);
    }

    #[test]
    fn pasted_text_is_read_as_json_or_as_a_line() {
        let json = ServiceError::parse(
            r#"Request failed: {"errorCode":"FeatureNotAvailable","message":"x","requestId":"r"}"#,
        )
        .unwrap();
        assert_eq!(json.code.as_deref(), Some("FeatureNotAvailable"));
        assert_eq!(json.request_id.as_deref(), Some("r"));
        let line = ServiceError::parse("HTTP 403 (InsufficientPrivileges): no").unwrap();
        assert_eq!(line.status, Some(403));
        assert_eq!(line.code.as_deref(), Some("InsufficientPrivileges"));
        assert_eq!(ServiceError::parse("it broke in 404 ways"), None);
        assert_eq!(ServiceError::parse("   "), None);
    }

    #[test]
    fn a_long_paste_is_cut_on_a_character_boundary() {
        let text = format!("HTTP 403 {}", "é".repeat(MAX_PASTE));
        assert_eq!(ServiceError::parse(&text).unwrap().status, Some(403));
    }
}
