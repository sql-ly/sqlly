//! Progressive disclosure for the connection editor.
//!
//! The form opens on the essentials (engine, server, database, sign-in,
//! name, environment). Everything else lives in collapsible sections whose
//! header carries a one-line summary of what is set inside. A section opens
//! on its own when it holds something worth seeing: a non-default value, a
//! failed save, or (for Safety) a Production environment. A click on the
//! header overrides that for the rest of the editor's life.

use std::collections::HashMap;

use sqlly_core::{ConnectionEnvironment, TlsMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum EditorSection {
    Safety,
    Security,
    Network,
    Behavior,
    Organization,
}

impl EditorSection {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Safety => "ce-sec-safety",
            Self::Security => "ce-sec-security",
            Self::Network => "ce-sec-network",
            Self::Behavior => "ce-sec-behavior",
            Self::Organization => "ce-sec-organization",
        }
    }

    pub(super) fn title_key(self) -> &'static str {
        match self {
            Self::Safety => "connections.editor.section_safety",
            Self::Security => "connections.editor.section_security",
            Self::Network => "connections.editor.section_network",
            Self::Behavior => "connections.editor.section_behavior",
            Self::Organization => "connections.editor.section_organization",
        }
    }
}

/// Plain-value view of the form used to decide openness and summaries.
#[derive(Clone, Debug, Default)]
pub(super) struct SectionSignals {
    pub environment: ConnectionEnvironment,
    pub block_select: bool,
    pub approved_changes: bool,
    pub ai_files: bool,
    pub rollback: bool,
    pub confirm_changes: bool,
    pub allow_unbounded: bool,
    pub production_override: Option<bool>,

    /// The engine uses the TLS mode select instead of Encrypt/Trust.
    pub tls_engine: bool,
    pub tls_mode: TlsMode,
    pub tls_files_set: bool,
    pub tls_ca: bool,
    pub tls_client_cert: bool,
    pub encrypt: bool,
    pub trust_certificate: bool,

    pub via_relay: bool,
    pub tunnel_profile: bool,
    pub ssh_host: Option<String>,
    pub ssh_jump: bool,
    pub proxy_host: Option<String>,
    pub kube: bool,
    pub ssm_target: Option<String>,

    pub timeout: String,
    pub startup_sql: bool,
    pub display_time_zone: bool,
    pub sentinel: bool,
    pub redis_cluster: bool,
    pub redis_node_map: bool,
    pub redis_delimiter: bool,
    pub semantic_model: bool,
    pub clickhouse_native_port: bool,

    pub client: String,
    pub project: String,
    pub notes: bool,
}

pub(super) const DEFAULT_TIMEOUT: &str = "30";

impl SectionSignals {
    /// Whether the section holds anything other than its defaults, which
    /// opens it automatically.
    pub(super) fn has_content(&self, section: EditorSection) -> bool {
        match section {
            EditorSection::Safety => {
                // "Skip confirmation for unbounded writes" is on by default,
                // so it cannot be the signal: only Production and an explicit
                // production-mode choice open Safety.
                self.environment == ConnectionEnvironment::Production
                    || self.production_override.is_some()
            }
            EditorSection::Security => {
                if self.tls_engine {
                    !matches!(self.tls_mode, TlsMode::VerifyFull | TlsMode::Legacy)
                        || self.tls_files_set
                } else {
                    !self.encrypt || self.trust_certificate
                }
            }
            EditorSection::Network => {
                self.via_relay
                    || self.tunnel_profile
                    || self.ssh_host.is_some()
                    || self.proxy_host.is_some()
                    || self.kube
                    || self.ssm_target.is_some()
            }
            EditorSection::Behavior => {
                let t = self.timeout.trim();
                (!t.is_empty() && t != DEFAULT_TIMEOUT)
                    || self.startup_sql
                    || self.display_time_zone
                    || self.sentinel
                    || self.redis_cluster
                    || self.redis_node_map
                    || self.redis_delimiter
                    || self.semantic_model
                    || self.clickhouse_native_port
            }
            EditorSection::Organization => {
                !self.client.trim().is_empty() || !self.project.trim().is_empty() || self.notes
            }
        }
    }
}

/// Header summary pieces as (key, placeholders). Kept as keys so the pure
/// logic is testable without the catalog; the caller localizes and joins
/// them with " · ". An empty list renders the section's "defaults" line.
pub(super) fn summary_parts(
    section: EditorSection,
    s: &SectionSignals,
) -> Vec<(&'static str, Vec<(&'static str, String)>)> {
    let mut out: Vec<(&'static str, Vec<(&'static str, String)>)> = Vec::new();
    match section {
        EditorSection::Safety => {
            // Name the protections that are on rather than counting them: a
            // count over four checkboxes, one of which is worded as a skip,
            // read as wrong.
            for (on, key) in [
                (s.block_select, "connections.editor.summary_select_only"),
                (
                    s.approved_changes,
                    "connections.editor.summary_approved_changes",
                ),
                (s.ai_files, "connections.editor.summary_ai_files"),
                (s.rollback, "connections.editor.summary_rollback"),
                (
                    s.confirm_changes,
                    "connections.editor.summary_confirm_changes",
                ),
                (
                    !s.allow_unbounded,
                    "connections.editor.summary_unbounded_confirmed",
                ),
            ] {
                if on {
                    out.push((key, vec![]));
                }
            }
            if out.is_empty() {
                out.push(("connections.editor.summary_no_guardrails", vec![]));
            }
            match s.production_override {
                Some(true) => out.push(("connections.editor.summary_production_forced_on", vec![])),
                Some(false) => {
                    out.push(("connections.editor.summary_production_forced_off", vec![]))
                }
                None => {}
            }
        }
        EditorSection::Security => {
            if s.tls_engine {
                out.push(("tls_mode", vec![]));
                if s.tls_ca {
                    out.push(("connections.editor.summary_ca_file", vec![]));
                }
                if s.tls_client_cert {
                    out.push(("connections.editor.summary_client_certificate", vec![]));
                }
            } else if s.encrypt {
                out.push(("connections.editor.summary_encrypted", vec![]));
                if s.trust_certificate {
                    out.push(("connections.editor.summary_trusts_certificate", vec![]));
                }
            } else {
                out.push(("connections.editor.summary_not_encrypted", vec![]));
            }
        }
        EditorSection::Network => {
            if s.via_relay {
                out.push(("connections.editor.summary_via_relay", vec![]));
            }
            if s.tunnel_profile {
                out.push(("connections.editor.summary_tunnel_profile", vec![]));
            }
            if let Some(h) = &s.proxy_host {
                out.push(if h.is_empty() {
                    ("connections.editor.summary_proxy_on", vec![])
                } else {
                    (
                        "connections.editor.summary_proxy",
                        vec![("host", h.clone())],
                    )
                });
            }
            if let Some(h) = &s.ssh_host {
                out.push(if h.is_empty() {
                    ("connections.editor.summary_ssh_on", vec![])
                } else {
                    ("connections.editor.summary_ssh", vec![("host", h.clone())])
                });
            }
            if s.ssh_host.is_some() && s.ssh_jump {
                out.push(("connections.editor.summary_jump_host", vec![]));
            }
            if s.kube {
                out.push(("connections.editor.summary_kube", vec![]));
            }
            if let Some(t) = &s.ssm_target {
                out.push(if t.is_empty() {
                    ("connections.editor.summary_ssm_on", vec![])
                } else {
                    (
                        "connections.editor.summary_ssm",
                        vec![("target", t.clone())],
                    )
                });
            }
            if out.is_empty() {
                out.push(("connections.editor.summary_direct", vec![]));
            }
        }
        EditorSection::Behavior => {
            let t = s.timeout.trim();
            let t = if t.is_empty() { DEFAULT_TIMEOUT } else { t };
            out.push((
                "connections.editor.summary_timeout",
                vec![("seconds", t.to_string())],
            ));
            if s.startup_sql {
                out.push(("connections.editor.summary_startup_sql", vec![]));
            }
            if s.display_time_zone {
                out.push(("connections.editor.summary_time_zone", vec![]));
            }
            if s.sentinel {
                out.push(("connections.editor.summary_sentinel", vec![]));
            }
            if s.redis_cluster || s.redis_node_map {
                out.push(("connections.editor.summary_cluster", vec![]));
            }
        }
        EditorSection::Organization => {
            let client = s.client.trim();
            let project = s.project.trim();
            match (client.is_empty(), project.is_empty()) {
                (false, false) => out.push((
                    "connections.editor.summary_client_project",
                    vec![("client", client.into()), ("project", project.into())],
                )),
                (false, true) => out.push((
                    "connections.editor.summary_client",
                    vec![("client", client.into())],
                )),
                (true, false) => out.push((
                    "connections.editor.summary_project",
                    vec![("project", project.into())],
                )),
                (true, true) => {}
            }
            if s.notes {
                out.push(("connections.editor.summary_notes", vec![]));
            }
            if out.is_empty() {
                out.push(("connections.editor.summary_none", vec![]));
            }
        }
    }
    out
}

/// Open/closed state: the user's explicit toggles win; otherwise the
/// section follows its content.
#[derive(Default)]
pub(super) struct SectionState {
    overrides: HashMap<EditorSection, bool>,
}

impl SectionState {
    pub(super) fn is_open(&self, section: EditorSection, signals: &SectionSignals) -> bool {
        self.overrides
            .get(&section)
            .copied()
            .unwrap_or_else(|| signals.has_content(section))
    }

    pub(super) fn toggle(&mut self, section: EditorSection, signals: &SectionSignals) {
        let open = self.is_open(section, signals);
        self.overrides.insert(section, !open);
    }

    /// After a failed save: drop "closed" overrides so every section that
    /// holds settings is visible again. Section-owned fields only validate
    /// when their feature is on, which is exactly when the section has
    /// content, so the field at fault is never left behind a closed header.
    pub(super) fn reveal_content(&mut self) {
        self.overrides.retain(|_, open| *open);
    }
}

/// Name used when the Name field is left blank: `server/database`, the
/// server alone, or a file engine's file name. Symbol-joined rather than
/// worded so the persisted name carries no translated text.
pub(super) fn suggested_name(server: &str, database: &str, file_engine: bool) -> String {
    let server = server.trim();
    if file_engine {
        return std::path::Path::new(server)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| server.to_string());
    }
    let database = database.trim();
    match (server.is_empty(), database.is_empty()) {
        (true, _) => String::new(),
        (false, true) => server.to_string(),
        (false, false) => format!("{server}/{database}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> SectionSignals {
        SectionSignals {
            tls_mode: TlsMode::VerifyFull,
            encrypt: true,
            timeout: DEFAULT_TIMEOUT.into(),
            ..SectionSignals::default()
        }
    }

    const ALL: [EditorSection; 5] = [
        EditorSection::Safety,
        EditorSection::Security,
        EditorSection::Network,
        EditorSection::Behavior,
        EditorSection::Organization,
    ];

    #[test]
    fn a_fresh_connection_opens_no_section() {
        let s = base();
        let state = SectionState::default();
        for section in ALL {
            assert!(
                !state.is_open(section, &s),
                "{section:?} opened on defaults"
            );
        }
    }

    #[test]
    fn production_opens_safety() {
        let s = SectionSignals {
            environment: ConnectionEnvironment::Production,
            ..base()
        };
        assert!(SectionState::default().is_open(EditorSection::Safety, &s));
        assert!(!SectionState::default().is_open(EditorSection::Security, &s));
    }

    #[test]
    fn non_default_values_open_their_section() {
        let cases: Vec<(EditorSection, SectionSignals)> = vec![
            (
                EditorSection::Security,
                SectionSignals {
                    tls_engine: true,
                    tls_mode: TlsMode::Require,
                    ..base()
                },
            ),
            (
                EditorSection::Security,
                SectionSignals {
                    tls_engine: true,
                    tls_files_set: true,
                    ..base()
                },
            ),
            (
                EditorSection::Security,
                SectionSignals {
                    trust_certificate: true,
                    ..base()
                },
            ),
            (
                EditorSection::Network,
                SectionSignals {
                    ssh_host: Some("bastion".into()),
                    ..base()
                },
            ),
            (
                EditorSection::Network,
                SectionSignals {
                    via_relay: true,
                    ..base()
                },
            ),
            (
                EditorSection::Behavior,
                SectionSignals {
                    timeout: "90".into(),
                    ..base()
                },
            ),
            (
                EditorSection::Behavior,
                SectionSignals {
                    startup_sql: true,
                    ..base()
                },
            ),
            (
                EditorSection::Organization,
                SectionSignals {
                    client: "Acme".into(),
                    ..base()
                },
            ),
            (
                EditorSection::Organization,
                SectionSignals {
                    notes: true,
                    ..base()
                },
            ),
            (
                EditorSection::Safety,
                SectionSignals {
                    production_override: Some(false),
                    ..base()
                },
            ),
        ];
        for (section, s) in cases {
            assert!(s.has_content(section), "{section:?} should open for {s:?}");
        }
    }

    #[test]
    fn user_toggle_beats_content() {
        let s = SectionSignals {
            ssh_host: Some("bastion".into()),
            ..base()
        };
        let mut state = SectionState::default();
        assert!(state.is_open(EditorSection::Network, &s));
        state.toggle(EditorSection::Network, &s);
        assert!(!state.is_open(EditorSection::Network, &s));
        state.toggle(EditorSection::Behavior, &s);
        assert!(state.is_open(EditorSection::Behavior, &s));
        state.reveal_content();
        assert!(state.is_open(EditorSection::Network, &s));
        assert!(state.is_open(EditorSection::Behavior, &s));
    }

    #[test]
    fn summaries_describe_what_is_set() {
        let keys = |section, s: &SectionSignals| {
            summary_parts(section, s)
                .into_iter()
                .map(|(k, _)| k)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(EditorSection::Network, &base()),
            ["connections.editor.summary_direct"]
        );
        let s = SectionSignals {
            ssh_host: Some("bastion".into()),
            via_relay: true,
            ..base()
        };
        assert_eq!(
            keys(EditorSection::Network, &s),
            [
                "connections.editor.summary_via_relay",
                "connections.editor.summary_ssh"
            ]
        );
        assert_eq!(
            keys(EditorSection::Organization, &base()),
            ["connections.editor.summary_none"]
        );
        // The default "skip confirmation" tick neither opens Safety nor
        // counts as a protection.
        let fresh = SectionSignals {
            allow_unbounded: true,
            ..base()
        };
        assert!(!fresh.has_content(EditorSection::Safety));
        assert_eq!(
            keys(EditorSection::Safety, &fresh),
            ["connections.editor.summary_no_guardrails"]
        );
        let prod = SectionSignals {
            block_select: true,
            rollback: true,
            allow_unbounded: true,
            ..base()
        };
        assert_eq!(
            keys(EditorSection::Safety, &prod),
            [
                "connections.editor.summary_select_only",
                "connections.editor.summary_rollback"
            ]
        );
    }

    #[test]
    fn suggested_name_uses_database_and_server() {
        assert_eq!(
            suggested_name("db.acme.io", "sales", false),
            "db.acme.io/sales"
        );
        assert_eq!(suggested_name("db.acme.io", "", false), "db.acme.io");
        assert_eq!(suggested_name("", "sales", false), "");
        assert_eq!(suggested_name("/data/app.sqlite", "", true), "app.sqlite");
    }
}
