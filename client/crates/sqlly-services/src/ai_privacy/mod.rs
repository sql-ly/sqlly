//! What SQLLY may send off this computer, in words: one description for each
//! [`Feature`], shared by the Privacy page and `sqlly-cli privacy`, and the
//! catalog facts attached to an AI question ([`grounding`]).

#[cfg(test)]
mod coverage;
pub mod grounding;
pub mod trail;

use sqlly_ai::outbound::{AiPreview, Feature, OfflineRule};
use sqlly_core::DisplayMessage;

/// One feature that can contact a host.
#[derive(Clone, Debug)]
pub struct FeatureInfo {
    pub name: DisplayMessage,
    /// What leaves, in one sentence.
    pub sends: DisplayMessage,
    /// The hosts it contacts when the user does not choose them; `None` when
    /// they come from a setting or the user's data.
    pub hosts: Option<&'static str>,
}

/// `(name, what it sends, fixed hosts)`.
pub fn describe(feature: Feature) -> FeatureInfo {
    let text = DisplayMessage::new;
    let (name, sends, hosts) = match feature {
        Feature::AiChat => (
            text("workbench.privacy.ai_chat_name", "AI chat and assistants"),
            text(
                "workbench.privacy.ai_chat_sends",
                "Your question, the conversation, attached text, and the schema and tool results the assistant reads",
            ),
            None,
        ),
        Feature::AiAutocomplete => (
            text("workbench.privacy.ai_autocomplete_name", "AI autocomplete"),
            text(
                "workbench.privacy.ai_autocomplete_sends",
                "The SQL around the cursor, and table and column names if you allow it",
            ),
            None,
        ),
        Feature::AiSummary => (
            text("workbench.privacy.ai_summary_name", "Query summaries"),
            text(
                "workbench.privacy.ai_summary_sends",
                "The text of the query you ran",
            ),
            None,
        ),
        Feature::AiReview => (
            text("workbench.privacy.ai_review_name", "AI review of changes"),
            text(
                "workbench.privacy.ai_review_sends",
                "The statement being reviewed",
            ),
            None,
        ),
        Feature::AiDecision => (
            text("workbench.privacy.ai_decision_name", "Decision model"),
            text(
                "workbench.privacy.ai_decision_sends",
                "SQL and schema names, and result values only if you allow row data",
            ),
            None,
        ),
        Feature::AiEmbeddings => (
            text(
                "workbench.privacy.ai_embeddings_name",
                "Embeddings and reranking",
            ),
            text(
                "workbench.privacy.ai_embeddings_sends",
                "Schema text for AI search, and the text or images you embed or rerank",
            ),
            None,
        ),
        Feature::AiSetup => (
            text(
                "workbench.privacy.ai_setup_name",
                "Model lists and connection checks",
            ),
            text(
                "workbench.privacy.ai_setup_sends",
                "Your provider key, to list models or test the connection",
            ),
            None,
        ),
        Feature::ModelDownload => (
            text("workbench.privacy.model_download_name", "Model downloads"),
            text(
                "workbench.privacy.model_download_sends",
                "The name of the model, which Ollama then downloads",
            ),
            None,
        ),
        Feature::AgentCli => (
            text("workbench.privacy.agent_cli_name", "Claude Code and Codex"),
            text(
                "workbench.privacy.agent_cli_sends",
                "Your question and what the program reads through SQLly; the program contacts its own provider",
            ),
            None,
        ),
        Feature::McpServers => (
            text("workbench.privacy.mcp_servers_name", "Your MCP servers"),
            text(
                "workbench.privacy.mcp_servers_sends",
                "Tool calls and their arguments, to the servers you added",
            ),
            None,
        ),
        Feature::MediaFetch => (
            text("workbench.privacy.media_fetch_name", "Images from links"),
            text(
                "workbench.privacy.media_fetch_sends",
                "A request for each image link in the data you preview",
            ),
            None,
        ),
        Feature::MapTiles => (
            text("workbench.privacy.map_tiles_name", "Map background"),
            text(
                "workbench.privacy.map_tiles_sends",
                "Which part of the map you are looking at",
            ),
            Some("tile.openstreetmap.org"),
        ),
        Feature::Updates => (
            text("workbench.privacy.updates_name", "Update check"),
            text(
                "workbench.privacy.updates_sends",
                "A request for the newest version when the app starts, and the download if you accept it",
            ),
            Some("sqlly.app"),
        ),
        Feature::Account => (
            text("workbench.privacy.account_name", "Account and license"),
            text(
                "workbench.privacy.account_sends",
                "Your sign-in, computer name, system, app version and a hashed machine ID",
            ),
            Some("sqlly.app"),
        ),
        Feature::AppStore => (
            text("workbench.privacy.app_store_name", "App Store purchase"),
            text(
                "workbench.privacy.app_store_sends",
                "Requests for the price, to buy and to restore the license, made by macOS with your Apple account",
            ),
            Some("apple.com"),
        ),
        Feature::Feedback => (
            text("workbench.privacy.feedback_name", "Feedback you send"),
            text(
                "workbench.privacy.feedback_sends",
                "The report you wrote and its attachments; an unsent report is tried again later",
            ),
            Some("sqlly.app"),
        ),
        Feature::ComponentDownload => (
            text(
                "workbench.privacy.component_download_name",
                "DACPAC component downloads",
            ),
            text(
                "workbench.privacy.component_download_sends",
                "A request for Microsoft's files, after you agree",
            ),
            Some("api.nuget.org, builds.dotnet.microsoft.com"),
        ),
        Feature::DuckDbExtensions => (
            text(
                "workbench.privacy.duckdb_extensions_name",
                "DuckDB extensions",
            ),
            text(
                "workbench.privacy.duckdb_extensions_sends",
                "A request for an extension a query needs, made by DuckDB itself",
            ),
            Some("extensions.duckdb.org"),
        ),
        Feature::CloudDiscovery => (
            text(
                "workbench.privacy.cloud_discovery_name",
                "Finding cloud servers",
            ),
            text(
                "workbench.privacy.cloud_discovery_sends",
                "Your Azure sign-in to list servers and read their metrics, checks of which servers answer, and requests for Azure's public price list",
            ),
            Some("management.azure.com"),
        ),
        Feature::PublicIp => (
            text("workbench.privacy.public_ip_name", "Public IP address"),
            text(
                "workbench.privacy.public_ip_sends",
                "A request that shows your address, for an Azure firewall rule",
            ),
            Some("api.ipify.org"),
        ),
        Feature::Webhooks => (
            text(
                "workbench.privacy.webhooks_name",
                "Results and alerts you send",
            ),
            text(
                "workbench.privacy.webhooks_sends",
                "Results and errors of notebooks, jobs, alerts and reports, by webhook, Slack, Teams or mail, to the addresses you set",
            ),
            None,
        ),
        Feature::AuditCopies => (
            text(
                "workbench.privacy.audit_copies_name",
                "Copies of the audit log",
            ),
            text(
                "workbench.privacy.audit_copies_sends",
                "Every entry of the audit log, to the log server or webhook you set; unsent entries wait",
            ),
            None,
        ),
        Feature::TeamLibrary => (
            text("workbench.privacy.team_library_name", "Team query library"),
            text(
                "workbench.privacy.team_library_sends",
                "Your library key, your searches, and the queries and links you share, to your team server",
            ),
            None,
        ),
        Feature::CloudStorage => (
            text(
                "workbench.privacy.cloud_storage_name",
                "Lakehouse files in cloud storage",
            ),
            text(
                "workbench.privacy.cloud_storage_sends",
                "Your sign-in to the storage, and requests to list folders and read files",
            ),
            None,
        ),
        Feature::ICloudSync => (
            text("workbench.privacy.icloud_sync_name", "iCloud sync"),
            text(
                "workbench.privacy.icloud_sync_sends",
                "Connections without passwords, snippets, saved queries and settings, through your iCloud Drive",
            ),
            None,
        ),
        Feature::Fabric => (
            text("workbench.privacy.fabric_name", "Microsoft Fabric"),
            text(
                "workbench.privacy.fabric_sends",
                "Your Microsoft sign-in and the requests you make in Fabric",
            ),
            Some("api.fabric.microsoft.com"),
        ),
        Feature::CloudSignIn => (
            text("workbench.privacy.cloud_sign_in_name", "Cloud sign-in"),
            text(
                "workbench.privacy.cloud_sign_in_sends",
                "Your sign-in to the cloud provider of a connection",
            ),
            None,
        ),
        Feature::SecretManager => (
            text("workbench.privacy.secret_manager_name", "Password vaults"),
            text(
                "workbench.privacy.secret_manager_sends",
                "Your sign-in to the vault and the name of the secret, when a connection needs its password or you test it",
            ),
            None,
        ),
        Feature::RelayConnection => (
            text("workbench.privacy.relay_connection_name", "SQLly relay"),
            text(
                "workbench.privacy.relay_connection_sends",
                "Encrypted traffic of connections you set to go through a relay",
            ),
            None,
        ),
        Feature::TeamServer => (
            text(
                "workbench.privacy.team_server_name",
                "Connections from a team server",
            ),
            text(
                "workbench.privacy.team_server_sends",
                "Your sign-in, this computer's name and your queries, to the team server that holds the connection",
            ),
            None,
        ),
        Feature::ReportServer => (
            text("workbench.privacy.report_server_name", "Report servers"),
            text(
                "workbench.privacy.report_server_sends",
                "Your sign-in and requests to report servers you added",
            ),
            None,
        ),
        Feature::DatabaseConnection => (
            text(
                "workbench.privacy.database_connection_name",
                "Database connections",
            ),
            text(
                "workbench.privacy.database_connection_sends",
                "Your sign-in and queries, to the databases you connect to",
            ),
            None,
        ),
    };
    FeatureInfo { name, sends, hosts }
}

/// What offline mode does to a feature, in words.
pub fn offline_text(feature: Feature) -> DisplayMessage {
    if feature == Feature::AppStore {
        return DisplayMessage::new(
            "workbench.privacy.rule_app_store",
            "Loading the price, buying and restoring are stopped. macOS can still contact the App Store about purchases",
        );
    }
    match feature.offline_rule() {
        OfflineRule::LocalOnly => DisplayMessage::new(
            "workbench.privacy.rule_local_only",
            "Stopped, except on this computer",
        ),
        OfflineRule::Stopped => DisplayMessage::new("workbench.privacy.rule_stopped", "Stopped"),
        OfflineRule::Connection => DisplayMessage::new(
            "workbench.privacy.rule_connection",
            "Keeps working: it is part of a connection",
        ),
        OfflineRule::NotCovered => DisplayMessage::new(
            "workbench.privacy.rule_not_covered",
            "Not stopped yet: do not use it when you need to be offline",
        ),
    }
}

/// What the offline switch cannot stop.
pub fn offline_limits() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.privacy.offline_limits",
        "Not covered: requests, downloads and programs already running are not stopped. The SQLly bridge and relay server are separate programs. SQLly cannot tell whether another program on this computer, such as an AI gateway or an agent you connected to SQLly, passes text on. macOS may still upload iCloud files that were written earlier.",
    )
}

/// Which AI requests are not shown before they go.
pub fn preview_limits() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.privacy.preview_limits",
        "The command line sends without asking under the first choice. AI questions about a connection through a relay or bridge are answered by the AI provider set up there, so their text is not shown here. An MCP server named in a question is asked first, before the request is shown.",
    )
}

/// Whether what a feature sends shows up in the session log. The others talk
/// through a database driver, a program of their own or macOS.
pub fn is_logged(feature: Feature) -> bool {
    !matches!(
        feature,
        Feature::AppStore
            | Feature::DuckDbExtensions
            | Feature::CloudStorage
            | Feature::Fabric
            | Feature::CloudSignIn
            | Feature::RelayConnection
            | Feature::ReportServer
            | Feature::DatabaseConnection
    )
}

pub fn preview_text(mode: AiPreview) -> DisplayMessage {
    match mode {
        AiPreview::FirstTime => DisplayMessage::new(
            "workbench.privacy.preview_first_time",
            "The first request of each session that leaves this computer",
        ),
        AiPreview::Elsewhere => DisplayMessage::new(
            "workbench.privacy.preview_elsewhere",
            "Every request that leaves this computer",
        ),
        AiPreview::All => DisplayMessage::new(
            "workbench.privacy.preview_all",
            "Every request, also to models on this computer",
        ),
        AiPreview::Never => DisplayMessage::new("workbench.privacy.preview_never", "Never"),
    }
}

/// Longest string shown whole in [`readable`]; a base64 image is longer.
const READABLE_STRING: usize = 20_000;

/// A request body laid out for reading: the same JSON, indented, with real
/// line breaks. Text that is not JSON comes back as it is. A very long string
/// is cut, and says how much is left out; the exact body stays available.
pub fn readable(body: &str) -> String {
    fn write(value: &serde_json::Value, indent: usize, out: &mut String) {
        use serde_json::Value;
        let pad = "  ".repeat(indent + 1);
        match value {
            Value::Object(fields) if !fields.is_empty() => {
                for (name, value) in fields {
                    out.push_str(&format!("\n{pad}{name}: "));
                    write(value, indent + 1, out);
                }
            }
            Value::Array(items) if !items.is_empty() => {
                for item in items {
                    out.push_str(&format!("\n{pad}- "));
                    write(item, indent + 1, out);
                }
            }
            Value::String(text) => {
                let shown: String = text.chars().take(READABLE_STRING).collect();
                let left = text.len() - shown.len();
                if shown.contains('\n') {
                    for line in shown.lines() {
                        out.push_str(&format!("\n{pad}{line}"));
                    }
                } else {
                    out.push_str(&shown);
                }
                if left > 0 {
                    out.push_str(&format!(" [+{left} bytes]"));
                }
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return body.to_string();
    };
    let mut out = String::new();
    write(&value, 0, &mut out);
    out.trim_start_matches('\n').to_string()
}

/// The features this build offers, for the Privacy page and `sqlly-cli privacy`.
pub fn offered_features() -> impl Iterator<Item = Feature> {
    use sqlly_core::release::{Feature as Released, is_released};
    Feature::ALL.into_iter().filter(|feature| match feature {
        Feature::AuditCopies => is_released(Released::AuditTrail),
        Feature::TeamLibrary => is_released(Released::TeamLibrary),
        Feature::CloudStorage => is_released(Released::Lakehouse),
        Feature::SecretManager => is_released(Released::Vault),
        Feature::TeamServer => is_released(Released::TeamServers),
        _ => true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_file_follows_the_release_of_the_privacy_page() {
        use sqlly_core::release;
        assert_eq!(
            sqlly_ai::outbound::PRIVACY_IS_RELEASED,
            release::is_released(release::Feature::Privacy)
        );
    }

    #[test]
    fn only_what_this_build_offers_is_listed() {
        use sqlly_core::release::{Feature as Released, is_released};
        let listed: Vec<_> = offered_features().collect();
        assert!(listed.contains(&Feature::AiChat) && listed.contains(&Feature::DatabaseConnection));
        assert_eq!(
            listed.contains(&Feature::TeamLibrary),
            is_released(Released::TeamLibrary)
        );
    }

    #[test]
    fn every_feature_says_what_it_sends() {
        let mut names = std::collections::BTreeSet::new();
        for feature in Feature::ALL {
            let info = describe(feature);
            let prefix = format!("workbench.privacy.{}_", feature.id());
            assert!(info.name.key().unwrap().starts_with(&prefix), "{feature:?}");
            assert!(info.sends.key().unwrap().starts_with(&prefix));
            assert!(names.insert(info.name.fallback().to_string()));
        }
    }

    /// macOS listens for purchases on its own, so the page must not say that
    /// all of it stops.
    #[test]
    fn the_app_store_row_says_what_macos_still_does() {
        let text = offline_text(Feature::AppStore);
        assert_ne!(text, offline_text(Feature::ModelDownload));
        assert!(text.fallback().contains("macOS can still contact"));
        assert!(!is_logged(Feature::AppStore));
    }

    #[test]
    fn a_readable_body_leaves_nothing_out_unsaid() {
        let body = r#"{"model":"m","messages":[{"role":"user","content":"line 1\nline 2"}],"n":3}"#;
        let text = readable(body);
        for part in ["model: m", "role: user", "line 1\n", "line 2", "n: 3"] {
            assert!(text.contains(part), "{part} missing in {text}");
        }
        assert_eq!(readable("not json"), "not json");

        let long = serde_json::json!({ "image": "é".repeat(READABLE_STRING + 5) }).to_string();
        assert!(readable(&long).ends_with("[+10 bytes]"));
    }
}
