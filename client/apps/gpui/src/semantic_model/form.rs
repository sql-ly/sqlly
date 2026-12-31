//! What the connection forms say about a semantic model's address and how
//! it signs in. The address decides both: Power BI takes a Microsoft Entra
//! account, Analysis Services over HTTP a user name and password.

use sqlly_core::{SemanticModelEndpoint, SemanticModelEndpointError as E};

use crate::connection_management::AuthMode;
use crate::localization::{format, text};
use crate::theme::Theme;

/// Why `server` is not an address SQLLY can use. `None` when it is, or when
/// nothing is typed yet.
pub(crate) fn address_error(server: &str) -> Option<String> {
    Some(match SemanticModelEndpoint::parse(server).err()? {
        E::Empty => return None,
        E::Malformed(_) => text("semantic_model.address.malformed"),
        E::AzureAnalysisServices => text("semantic_model.address.azure_analysis_services"),
        E::NativeServer(name) => {
            format("semantic_model.address.native_server", &[("server", &name)])
        }
        E::OtherTenant(tenant) => format(
            "semantic_model.address.other_tenant",
            &[("tenant", &tenant)],
        ),
        E::UnsupportedCloud(host) => format(
            "semantic_model.address.unsupported_cloud",
            &[("host", &host)],
        ),
        E::NotAModelLink => text("semantic_model.address.not_a_model_link"),
        E::ConnectionString => text("semantic_model.address.connection_string"),
        E::MissingPath(host) => format("semantic_model.address.missing_path", &[("host", &host)]),
    })
}

/// The sign-in `server` takes, once it is an address.
pub(crate) fn sign_in_for(server: &str) -> Option<AuthMode> {
    let endpoint = SemanticModelEndpoint::parse(server).ok()?;
    Some(if endpoint.is_power_bi() {
        AuthMode::EntraBrowser
    } else {
        AuthMode::SqlLogin
    })
}

/// The sign-in to switch to because of a new address, when `current` cannot
/// be used with it. A token someone chose for Power BI is kept.
pub(crate) fn sign_in_change(server: &str, current: AuthMode) -> Option<AuthMode> {
    let wanted = sign_in_for(server)?;
    let fits = match wanted {
        AuthMode::EntraBrowser => matches!(current, AuthMode::EntraBrowser | AuthMode::AuthToken),
        _ => current == wanted,
    };
    (!fits).then_some(wanted)
}

/// The line under the address: what it accepts, or a warning that a password
/// would cross the network readable.
pub(crate) fn address_hint(server: &str) -> (String, bool) {
    match SemanticModelEndpoint::parse(server) {
        Ok(endpoint) if endpoint.is_readable_on_the_network() => {
            (text("semantic_model.form.plaintext_warning"), true)
        }
        _ => (text("semantic_model.form.address_hint"), false),
    }
}

/// [`address_hint`] as the line both connection forms show.
pub(crate) fn render_address_hint(server: &str) -> gpui::Div {
    use gpui::{InteractiveElement as _, ParentElement as _, Styled as _};
    let (hint, warning) = address_hint(server);
    gpui::div()
        .debug_selector(move || {
            if warning {
                "model-address-warning".to_string()
            } else {
                "model-address-hint".to_string()
            }
        })
        .whitespace_normal()
        .text_size(gpui::px(Theme::font_size()))
        .text_color(if warning {
            Theme::warning()
        } else {
            Theme::text_dim()
        })
        .child(hint)
}

/// `Sales @ Finance` from the address and model, for a connection nobody
/// named.
pub(crate) fn place(server: &str) -> Option<String> {
    match SemanticModelEndpoint::parse(server).ok()? {
        SemanticModelEndpoint::PowerBi { workspace, .. } => Some(match workspace {
            sqlly_core::PowerBiWorkspace::Name(name) => name,
            _ => "Power BI".to_string(),
        }),
        SemanticModelEndpoint::Xmla { host, .. } => Some(host),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_picks_the_sign_in() {
        assert_eq!(
            sign_in_for("powerbi://api.powerbi.com/v1.0/myorg/Finance"),
            Some(AuthMode::EntraBrowser)
        );
        assert_eq!(
            sign_in_for("https://bi.example/olap/msmdpump.dll"),
            Some(AuthMode::SqlLogin)
        );
        assert_eq!(sign_in_for("bi.example"), None);
        let workspace = "powerbi://api.powerbi.com/v1.0/myorg/Finance";
        assert_eq!(sign_in_change(workspace, AuthMode::AuthToken), None);
        assert_eq!(
            sign_in_change(workspace, AuthMode::SqlLogin),
            Some(AuthMode::EntraBrowser)
        );
        assert_eq!(
            sign_in_change("https://bi.example/olap/msmdpump.dll", AuthMode::AuthToken),
            Some(AuthMode::SqlLogin)
        );
    }

    #[test]
    fn every_refused_address_has_a_reason() {
        for bad in [
            "asazure://x/y",
            "server\\instance",
            "https://bi.example",
            "powerbi://api.powerbi.com/v1.0/contoso.com/W",
            "powerbi://api.powerbi.cn/v1.0/myorg/W",
            "https://app.powerbi.com/home",
            "ftp://x/y",
            "Data Source=https://bi/olap/msmdpump.dll;Password=p;Roles=Reader",
        ] {
            let said = address_error(bad).unwrap();
            assert!(!said.contains("semantic_model."), "{said}");
        }
        assert_eq!(address_error(""), None);
        assert_eq!(address_error("https://bi.example/olap/msmdpump.dll"), None);
    }

    #[test]
    fn a_readable_password_is_warned_about() {
        assert!(address_hint("http://bi.example/olap/msmdpump.dll").1);
        assert!(!address_hint("https://bi.example/olap/msmdpump.dll").1);
        assert!(!address_hint("http://localhost:8080/olap/msmdpump.dll").1);
    }

    #[test]
    fn names_come_from_the_workspace_or_host() {
        assert_eq!(
            place("powerbi://api.powerbi.com/v1.0/myorg/Finance%20Team").as_deref(),
            Some("Finance Team")
        );
        assert_eq!(
            place("https://bi.example/olap/msmdpump.dll").as_deref(),
            Some("bi.example")
        );
    }
}
