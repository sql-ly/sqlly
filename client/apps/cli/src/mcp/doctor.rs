//! `sqlly-cli mcp doctor [--json]`: local diagnostics for SQLLY's MCP server,
//! plus `install`, `uninstall`, and `repair` client config helpers.

use std::time::SystemTime;

use chrono::Utc;
use serde::Serialize;
use sqlly_services::mcp::audit;
use sqlly_services::mcp::break_glass;
use sqlly_services::mcp::heartbeat::{self, DEFAULT_STALE_AFTER};
use sqlly_services::mcp::host::{FileStore, StoreSource};
use sqlly_services::mcp::installer::{
    InstallState, McpClientTarget, detect_client_status, install_client, repair_client,
    uninstall_client,
};
use sqlly_services::mcp::policy::{AuditRetention, McpMode, load_policy};
use sqlly_services::mcp::proposals;

#[derive(Debug, Serialize)]
pub struct ClientInstallStatus {
    pub client: &'static str,
    pub cli_name: &'static str,
    pub config_path: Option<String>,
    pub file_exists: bool,
    pub sqlly_configured: bool,
    pub status: String,
}

#[derive(Debug, Serialize)]
pub struct McpDoctorReport {
    pub ok: bool,
    pub global_mode: String,
    pub max_rows: usize,
    pub cell_char_limit: usize,
    pub idle_timeout_secs: u64,
    pub audit_retention_days: Option<u32>,
    pub pii_masking_enabled: bool,
    pub pii_masking_mode: String,
    pub saved_resources_enabled: bool,
    pub desktop_app_alive: bool,
    pub total_connections: usize,
    pub exposed_connections: usize,
    pub production_connections: usize,
    /// Production connections agents may use without break-glass.
    pub production_full_access: usize,
    pub locked_connections: usize,
    pub pending_proposals: usize,
    pub active_write_sessions: usize,
    pub active_break_glass_grants: usize,
    pub recent_audit_entries: usize,
    pub clients: Vec<ClientInstallStatus>,
    pub warnings: Vec<String>,
}

fn default_cli_path() -> String {
    std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "sqlly-cli".to_string())
}

fn parse_client_target(name: &str) -> anyhow::Result<McpClientTarget> {
    McpClientTarget::from_cli_name(name).ok_or_else(|| {
        let valid: Vec<&str> = McpClientTarget::all()
            .iter()
            .map(McpClientTarget::cli_name)
            .collect();
        anyhow::anyhow!(
            "unknown MCP client `{name}`; valid clients: {}",
            valid.join(", ")
        )
    })
}

pub fn run_install(client: &str, cli_path: Option<&str>) -> anyhow::Result<()> {
    let target = parse_client_target(client)?;
    let cli = cli_path
        .map(ToString::to_string)
        .unwrap_or_else(default_cli_path);
    let outcome = install_client(target, &cli).map_err(|e| anyhow::anyhow!(e))?;
    println!(
        "Installed SQLLY MCP for {} in {}",
        target.display_name(),
        outcome.config_path.display()
    );
    if let Some(bak) = outcome.backup_path {
        println!("Backup saved to {}", bak.display());
    }
    Ok(())
}

pub fn run_uninstall(client: &str) -> anyhow::Result<()> {
    let target = parse_client_target(client)?;
    let removed = uninstall_client(target).map_err(|e| anyhow::anyhow!(e))?;
    if removed {
        println!("Removed SQLLY MCP entry from {}", target.display_name());
    } else {
        println!("No SQLLY MCP entry found for {}", target.display_name());
    }
    Ok(())
}

pub fn run_repair(client: Option<&str>, cli_path: Option<&str>) -> anyhow::Result<()> {
    let cli = cli_path
        .map(ToString::to_string)
        .unwrap_or_else(default_cli_path);
    if let Some(name) = client {
        let target = parse_client_target(name)?;
        let outcome = repair_client(target, &cli).map_err(|e| anyhow::anyhow!(e))?;
        if outcome.already_current {
            println!(
                "{} is already up to date ({})",
                target.display_name(),
                outcome.config_path.display()
            );
        } else {
            println!(
                "Repaired SQLLY MCP for {} in {}",
                target.display_name(),
                outcome.config_path.display()
            );
        }
        return Ok(());
    }

    let mut repaired_count = 0usize;
    for &target in McpClientTarget::all() {
        let status = detect_client_status(target, &cli);
        if matches!(status.state, InstallState::StalePath { .. }) {
            let outcome = repair_client(target, &cli).map_err(|e| anyhow::anyhow!(e))?;
            println!(
                "Repaired {} ({})",
                target.display_name(),
                outcome.config_path.display()
            );
            repaired_count += 1;
        }
    }
    if repaired_count == 0 {
        println!("All installed MCP client configs are already up to date.");
    }
    Ok(())
}

pub fn collect_report() -> McpDoctorReport {
    let policy = load_policy();
    let store = FileStore;
    let mut warnings = Vec::new();
    if let Some(file) = policy.unreadable() {
        warnings.push(format!(
            "SQLLY can't read its MCP settings file {file}. Agents get no tables until it is repaired, or replaced under Settings ▸ AI ▸ MCP. The limits, masking and other settings in this report are not those of the file."
        ));
    }
    let expected_cli = default_cli_path();

    let (
        total_connections,
        exposed_connections,
        production_connections,
        production_full_access,
        locked_connections,
    ) = match store.load() {
        Ok(view) => {
            let profiles = &view.profiles;
            let mut exposed = 0usize;
            let mut prod = 0usize;
            let mut full_access = 0usize;
            let mut locked = 0usize;
            for p in profiles {
                if view.production_guard(p).is_production {
                    prod += 1;
                    if policy.allows_full_production_access(p.id.0) {
                        full_access += 1;
                    }
                }
                if !policy.allows_connection(p.id.0) {
                    locked += 1;
                } else {
                    exposed += 1;
                }
            }
            (profiles.len(), exposed, prod, full_access, locked)
        }
        Err(err) => {
            warnings.push(format!("Could not read saved connections: {err}"));
            (0, 0, 0, 0, 0)
        }
    };

    let desktop_app_alive = heartbeat::app_is_alive(SystemTime::now(), DEFAULT_STALE_AFTER);
    if !desktop_app_alive && policy.mode == McpMode::ReadWriteConfirm {
        warnings.push(
            "SQLLY desktop app heartbeat is stale: open_in_app and propose_write will warn until SQLLY is open."
                .into(),
        );
    }
    if total_connections == 0 {
        warnings.push(
            "No saved connections found. Add a connection in the SQLLY desktop app first.".into(),
        );
    } else if exposed_connections == 0 {
        warnings.push(
            "All saved connections are locked out by the current MCP policy (Settings ▸ AI ▸ MCP)."
                .into(),
        );
    }

    let now = Utc::now();
    let pending_proposals = proposals::list_pending().map(|v| v.len()).unwrap_or(0);
    let active_write_sessions = proposals::list_active_sessions(now).len();
    let active_break_glass_grants = break_glass::list_active_break_glass(now).len();
    let recent_audit_entries = audit::read_recent(100).map(|v| v.len()).unwrap_or(0);

    let mut stale_clients = Vec::new();
    let clients: Vec<ClientInstallStatus> = McpClientTarget::all()
        .iter()
        .map(|&target| {
            let cs = detect_client_status(target, &expected_cli);
            let file_exists = cs.config_path.as_ref().is_some_and(|p| p.exists());
            let (sqlly_configured, status) = match &cs.state {
                InstallState::Installed { .. } => (true, "installed".to_string()),
                InstallState::StalePath {
                    configured_command, ..
                } => {
                    stale_clients.push(target.cli_name());
                    (
                        true,
                        format!("stale_path (configured: {configured_command})"),
                    )
                }
                InstallState::NotInstalled => (false, "not_installed".to_string()),
                InstallState::ConfigUnreadable { error } => {
                    (false, format!("unreadable ({error})"))
                }
            };
            ClientInstallStatus {
                client: target.display_name(),
                cli_name: target.cli_name(),
                config_path: cs.config_path.map(|p| p.display().to_string()),
                file_exists,
                sqlly_configured,
                status,
            }
        })
        .collect();

    if !stale_clients.is_empty() {
        warnings.push(format!(
            "Stale sqlly-cli path detected in: {}. Run `sqlly-cli mcp repair` to update.",
            stale_clients.join(", ")
        ));
    }
    if !clients.iter().any(|c| c.sqlly_configured) {
        warnings.push(
            "No local MCP client config has a `sqlly` entry yet. Run `sqlly-cli mcp install <client>`."
                .into(),
        );
    }

    let audit_retention_days = match policy.audit_retention {
        AuditRetention::Days(d) => Some(d),
        AuditRetention::Forever => None,
    };
    let global_mode = match policy.mode {
        McpMode::ReadOnly => "read_only".into(),
        McpMode::ReadWriteConfirm => "read_write_confirm".into(),
    };
    let pii_masking_mode = format!("{:?}", policy.pii_masking.mode).to_ascii_lowercase();

    McpDoctorReport {
        ok: total_connections > 0 && exposed_connections > 0,
        global_mode,
        max_rows: policy.max_rows,
        cell_char_limit: policy.cell_char_limit,
        idle_timeout_secs: policy.idle_timeout_secs,
        audit_retention_days,
        pii_masking_enabled: policy.pii_masking.enabled,
        pii_masking_mode,
        saved_resources_enabled: policy.expose_saved_resources,
        desktop_app_alive,
        total_connections,
        exposed_connections,
        production_connections,
        production_full_access,
        locked_connections,
        pending_proposals,
        active_write_sessions,
        active_break_glass_grants,
        recent_audit_entries,
        clients,
        warnings,
    }
}

pub fn run(json: bool) -> anyhow::Result<()> {
    let report = collect_report();
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("SQLLY MCP Doctor");
    println!("================");
    println!("Global ceiling:     {}", report.global_mode);
    println!(
        "Row / cell limits:  {} rows, {} chars/cell (idle timeout {}s)",
        report.max_rows, report.cell_char_limit, report.idle_timeout_secs
    );
    println!(
        "PII masking:        {} (mode: {})",
        if report.pii_masking_enabled {
            "enabled"
        } else {
            "disabled"
        },
        report.pii_masking_mode
    );
    println!(
        "Saved resources:    {}",
        if report.saved_resources_enabled {
            "enabled (saved-queries, snippets, history/recent)"
        } else {
            "disabled"
        }
    );
    println!(
        "Audit retention:    {}",
        report
            .audit_retention_days
            .map(|d| format!("{d} days"))
            .unwrap_or_else(|| "forever".into())
    );
    println!(
        "Desktop heartbeat:  {}",
        if report.desktop_app_alive {
            "alive (proposals & open_in_app ready)"
        } else {
            "not detected (open SQLLY desktop app for proposals)"
        }
    );
    println!(
        "Connections:        {} total ({} exposed, {} locked, {} production, {} of them with full access)",
        report.total_connections,
        report.exposed_connections,
        report.locked_connections,
        report.production_connections,
        report.production_full_access
    );
    println!(
        "Live state:         {} pending proposals, {} active write sessions, {} break-glass grants, {} recent audit entries",
        report.pending_proposals,
        report.active_write_sessions,
        report.active_break_glass_grants,
        report.recent_audit_entries
    );
    println!("\nClient configs:");
    for c in &report.clients {
        println!(
            "  - {:<16} {:<24} ({})",
            c.client,
            c.status,
            c.config_path.as_deref().unwrap_or("unknown path")
        );
    }
    if !report.warnings.is_empty() {
        println!("\nWarnings:");
        for w in &report.warnings {
            println!("  ! {w}");
        }
    }
    Ok(())
}
