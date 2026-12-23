use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpClientTarget {
    ClaudeDesktop,
    ClaudeCode,
    Codex,
    Cursor,
    Windsurf,
    VsCode,
    Zed,
    OpenCode,
    JetBrains,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientConfigFormat {
    McpServers,
    VsCodeServers,
    ZedContextServers,
    OpenCodeMcp,
    /// `[mcp_servers.<name>]` tables in Codex's `config.toml`.
    CodexToml,
}

impl McpClientTarget {
    pub fn all() -> &'static [Self] {
        &[
            Self::ClaudeDesktop,
            Self::ClaudeCode,
            Self::Codex,
            Self::Cursor,
            Self::Windsurf,
            Self::VsCode,
            Self::Zed,
            Self::OpenCode,
            Self::JetBrains,
        ]
    }

    pub fn from_cli_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude-desktop" | "claude_desktop" => Some(Self::ClaudeDesktop),
            "claude-code" | "claude_code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "cursor" => Some(Self::Cursor),
            "windsurf" => Some(Self::Windsurf),
            "vscode" | "vs-code" | "vs_code" => Some(Self::VsCode),
            "zed" => Some(Self::Zed),
            "opencode" | "open-code" | "open_code" => Some(Self::OpenCode),
            "jetbrains" | "jet-brains" | "jet_brains" => Some(Self::JetBrains),
            _ => None,
        }
    }

    pub fn cli_name(&self) -> &'static str {
        match self {
            Self::ClaudeDesktop => "claude-desktop",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Windsurf => "windsurf",
            Self::VsCode => "vscode",
            Self::Zed => "zed",
            Self::OpenCode => "opencode",
            Self::JetBrains => "jetbrains",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::ClaudeDesktop => "Claude Desktop",
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Cursor => "Cursor",
            Self::Windsurf => "Windsurf",
            Self::VsCode => "VS Code",
            Self::Zed => "Zed",
            Self::OpenCode => "OpenCode",
            Self::JetBrains => "JetBrains",
        }
    }

    pub fn config_format(&self) -> ClientConfigFormat {
        match self {
            Self::ClaudeDesktop
            | Self::ClaudeCode
            | Self::Cursor
            | Self::Windsurf
            | Self::JetBrains => ClientConfigFormat::McpServers,
            Self::VsCode => ClientConfigFormat::VsCodeServers,
            Self::Zed => ClientConfigFormat::ZedContextServers,
            Self::OpenCode => ClientConfigFormat::OpenCodeMcp,
            Self::Codex => ClientConfigFormat::CodexToml,
        }
    }

    pub fn config_path(&self) -> Option<PathBuf> {
        let home = dirs::home_dir()?;
        match self {
            Self::ClaudeDesktop => {
                #[cfg(target_os = "macos")]
                {
                    Some(
                        home.join("Library")
                            .join("Application Support")
                            .join("Claude")
                            .join("claude_desktop_config.json"),
                    )
                }
                #[cfg(not(target_os = "macos"))]
                {
                    dirs::config_dir().map(|c| c.join("Claude").join("claude_desktop_config.json"))
                }
            }
            Self::ClaudeCode => Some(home.join(".claude.json")),
            Self::Codex => Some(
                std::env::var_os("CODEX_HOME")
                    .filter(|dir| !dir.is_empty())
                    .map_or_else(|| home.join(".codex"), PathBuf::from)
                    .join("config.toml"),
            ),
            Self::Cursor => Some(home.join(".cursor").join("mcp.json")),
            Self::Windsurf => Some(
                home.join(".codeium")
                    .join("windsurf")
                    .join("mcp_config.json"),
            ),
            Self::VsCode => {
                #[cfg(target_os = "macos")]
                {
                    Some(
                        home.join("Library")
                            .join("Application Support")
                            .join("Code")
                            .join("User")
                            .join("mcp.json"),
                    )
                }
                #[cfg(not(target_os = "macos"))]
                {
                    dirs::config_dir().map(|c| c.join("Code").join("User").join("mcp.json"))
                }
            }
            Self::Zed => {
                #[cfg(target_os = "windows")]
                {
                    dirs::config_dir().map(|c| c.join("Zed").join("settings.json"))
                }
                #[cfg(not(target_os = "windows"))]
                {
                    Some(home.join(".config").join("zed").join("settings.json"))
                }
            }
            Self::OpenCode => {
                #[cfg(target_os = "windows")]
                {
                    dirs::config_dir().map(|c| c.join("opencode").join("opencode.json"))
                }
                #[cfg(not(target_os = "windows"))]
                {
                    Some(home.join(".config").join("opencode").join("opencode.json"))
                }
            }
            Self::JetBrains => dirs::config_dir().map(|c| c.join("JetBrains").join("mcp.json")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallState {
    Installed {
        command: String,
    },
    StalePath {
        configured_command: String,
        expected_command: String,
    },
    NotInstalled,
    ConfigUnreadable {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientStatus {
    pub target: McpClientTarget,
    pub config_path: Option<PathBuf>,
    pub state: InstallState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallOutcome {
    pub target: McpClientTarget,
    pub config_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub already_current: bool,
}

fn container_key(format: ClientConfigFormat) -> &'static str {
    match format {
        ClientConfigFormat::McpServers => "mcpServers",
        ClientConfigFormat::VsCodeServers => "servers",
        ClientConfigFormat::ZedContextServers => "context_servers",
        ClientConfigFormat::OpenCodeMcp => "mcp",
        ClientConfigFormat::CodexToml => "mcp_servers",
    }
}

fn build_server_entry(format: ClientConfigFormat, cli_path: &str) -> serde_json::Value {
    match format {
        ClientConfigFormat::McpServers | ClientConfigFormat::CodexToml => serde_json::json!({
            "command": cli_path,
            "args": ["mcp"]
        }),
        ClientConfigFormat::VsCodeServers => serde_json::json!({
            "type": "stdio",
            "command": cli_path,
            "args": ["mcp"]
        }),
        ClientConfigFormat::ZedContextServers => serde_json::json!({
            "command": {
                "path": cli_path,
                "args": ["mcp"],
                "env": {}
            }
        }),
        ClientConfigFormat::OpenCodeMcp => serde_json::json!({
            "type": "local",
            "command": [cli_path, "mcp"],
            "enabled": true
        }),
    }
}

fn extract_configured_command(
    format: ClientConfigFormat,
    entry: &serde_json::Value,
) -> Option<String> {
    match format {
        ClientConfigFormat::McpServers
        | ClientConfigFormat::VsCodeServers
        | ClientConfigFormat::CodexToml => entry
            .get("command")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        ClientConfigFormat::ZedContextServers => entry
            .get("command")
            .and_then(|v| {
                v.get("path")
                    .and_then(|p| p.as_str())
                    .or_else(|| v.as_str())
            })
            .map(ToString::to_string),
        ClientConfigFormat::OpenCodeMcp => entry
            .get("command")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
    }
}

/// Parses a client config for reading. TOML is converted to the equivalent JSON
/// value so status detection is the same for every client.
fn parse_config(format: ClientConfigFormat, text: &str) -> Result<serde_json::Value, String> {
    if format == ClientConfigFormat::CodexToml {
        toml_edit::de::from_str(text).map_err(|error| format!("invalid TOML: {error}"))
    } else {
        serde_json::from_str(text).map_err(|error| format!("invalid JSON: {error}"))
    }
}

/// Adds or updates the `sqlly` server in Codex's TOML, keeping comments,
/// formatting and any extra options already set on the entry.
fn upsert_codex_entry(text: &str, cli_path: &str) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|error| format!("existing config is not valid TOML: {error}"))?;
    let key = container_key(ClientConfigFormat::CodexToml);
    let servers = doc
        .entry(key)
        .or_insert_with(|| {
            let mut table = toml_edit::Table::new();
            table.set_implicit(true);
            toml_edit::Item::Table(table)
        })
        .as_table_like_mut()
        .ok_or_else(|| format!("existing `{key}` field is not a TOML table"))?;
    if servers
        .get("sqlly")
        .is_none_or(|entry| !entry.is_table_like())
    {
        servers.insert("sqlly", toml_edit::table());
    }
    let entry = servers
        .get_mut("sqlly")
        .and_then(toml_edit::Item::as_table_like_mut)
        .ok_or_else(|| format!("existing `{key}.sqlly` field is not a TOML table"))?;
    // Codex rejects an entry that is both a URL server and a command server.
    entry.remove("url");
    entry.insert("command", toml_edit::value(cli_path));
    entry.insert(
        "args",
        toml_edit::value(toml_edit::Array::from_iter(["mcp"])),
    );
    Ok(doc.to_string())
}

/// Removes the `sqlly` server from Codex's TOML; `None` when it is not there.
fn remove_codex_entry(text: &str) -> Result<Option<String>, String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|error| format!("existing config is not valid TOML: {error}"))?;
    let removed = doc
        .get_mut(container_key(ClientConfigFormat::CodexToml))
        .and_then(toml_edit::Item::as_table_like_mut)
        .and_then(|servers| servers.remove("sqlly"));
    Ok(removed.map(|_| doc.to_string()))
}

pub fn detect_client_status(target: McpClientTarget, expected_cli: &str) -> ClientStatus {
    let Some(path) = target.config_path() else {
        return ClientStatus {
            target,
            config_path: None,
            state: InstallState::ConfigUnreadable {
                error: "could not determine home/config directory".to_string(),
            },
        };
    };
    detect_client_status_at(target, &path, expected_cli)
}

pub fn detect_client_status_at(
    target: McpClientTarget,
    path: &Path,
    expected_cli: &str,
) -> ClientStatus {
    if !path.exists() {
        return ClientStatus {
            target,
            config_path: Some(path.to_path_buf()),
            state: InstallState::NotInstalled,
        };
    }

    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            return ClientStatus {
                target,
                config_path: Some(path.to_path_buf()),
                state: InstallState::ConfigUnreadable {
                    error: error.to_string(),
                },
            };
        }
    };

    if text.trim().is_empty() {
        return ClientStatus {
            target,
            config_path: Some(path.to_path_buf()),
            state: InstallState::NotInstalled,
        };
    }

    let format = target.config_format();
    let root = match parse_config(format, &text) {
        Ok(v) => v,
        Err(error) => {
            return ClientStatus {
                target,
                config_path: Some(path.to_path_buf()),
                state: InstallState::ConfigUnreadable { error },
            };
        }
    };

    let Some(entry) = root.get(container_key(format)).and_then(|c| c.get("sqlly")) else {
        return ClientStatus {
            target,
            config_path: Some(path.to_path_buf()),
            state: InstallState::NotInstalled,
        };
    };

    let state = match extract_configured_command(format, entry) {
        // The app and a separately installed `sqlly-cli` both serve MCP, so any
        // program that still exists counts, not just the one asking.
        Some(cmd)
            if cmd == expected_cli
                || (Path::new(&cmd).is_absolute() && Path::new(&cmd).is_file()) =>
        {
            InstallState::Installed { command: cmd }
        }
        Some(cmd) => InstallState::StalePath {
            configured_command: cmd,
            expected_command: expected_cli.to_string(),
        },
        None => InstallState::StalePath {
            configured_command: String::new(),
            expected_command: expected_cli.to_string(),
        },
    };

    ClientStatus {
        target,
        config_path: Some(path.to_path_buf()),
        state,
    }
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut bak = path.as_os_str().to_os_string();
    bak.push(".bak");
    PathBuf::from(bak)
}

fn write_atomic_text(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("mcp-config.json");
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        // These files can hold tokens: keep a private config private.
        if let Ok(metadata) = std::fs::metadata(path) {
            file.set_permissions(metadata.permissions())?;
        }
        std::io::Write::write_all(&mut file, content.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    Ok(())
}

pub fn install_client(target: McpClientTarget, cli_path: &str) -> Result<InstallOutcome, String> {
    let path = target
        .config_path()
        .ok_or_else(|| "could not determine home/config directory".to_string())?;
    install_client_at(target, &path, cli_path)
}

pub fn install_client_at(
    target: McpClientTarget,
    path: &Path,
    cli_path: &str,
) -> Result<InstallOutcome, String> {
    let (existing, backup_path) = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
        let bak = backup_path_for(path);
        std::fs::copy(path, &bak).map_err(|error| error.to_string())?;
        (Some(text), Some(bak))
    } else {
        (None, None)
    };

    let format = target.config_format();
    if format == ClientConfigFormat::CodexToml {
        let rendered = upsert_codex_entry(existing.as_deref().unwrap_or_default(), cli_path)?;
        write_atomic_text(path, &rendered)?;
        return Ok(InstallOutcome {
            target,
            config_path: path.to_path_buf(),
            backup_path,
            already_current: false,
        });
    }

    let mut root: serde_json::Value = match existing.as_deref() {
        Some(text) if !text.trim().is_empty() => serde_json::from_str(text)
            .map_err(|error| format!("existing config is not valid JSON: {error}"))?,
        _ => serde_json::json!({}),
    };
    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| "existing config root must be a JSON object".to_string())?;

    let key = container_key(format);
    let container = root_obj
        .entry(key.to_string())
        .or_insert_with(|| serde_json::json!({}));
    let container_obj = container
        .as_object_mut()
        .ok_or_else(|| format!("existing `{key}` field is not a JSON object"))?;

    container_obj.insert("sqlly".to_string(), build_server_entry(format, cli_path));

    let rendered = serde_json::to_string_pretty(&root).map_err(|error| error.to_string())?;
    write_atomic_text(path, &format!("{rendered}\n"))?;

    Ok(InstallOutcome {
        target,
        config_path: path.to_path_buf(),
        backup_path,
        already_current: false,
    })
}

pub fn uninstall_client(target: McpClientTarget) -> Result<bool, String> {
    let path = target
        .config_path()
        .ok_or_else(|| "could not determine home/config directory".to_string())?;
    uninstall_client_at(target, &path)
}

pub fn uninstall_client_at(target: McpClientTarget, path: &Path) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    if text.trim().is_empty() {
        return Ok(false);
    }
    if target.config_format() == ClientConfigFormat::CodexToml {
        let Some(rendered) = remove_codex_entry(&text)? else {
            return Ok(false);
        };
        std::fs::copy(path, backup_path_for(path)).map_err(|error| error.to_string())?;
        write_atomic_text(path, &rendered)?;
        return Ok(true);
    }
    let mut root: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("existing config is not valid JSON: {error}"))?;
    let Some(root_obj) = root.as_object_mut() else {
        return Err("existing config root must be a JSON object".to_string());
    };

    let key = container_key(target.config_format());
    let Some(container_obj) = root_obj.get_mut(key).and_then(|v| v.as_object_mut()) else {
        return Ok(false);
    };
    if container_obj.remove("sqlly").is_none() {
        return Ok(false);
    }

    let bak = backup_path_for(path);
    std::fs::copy(path, &bak).map_err(|error| error.to_string())?;

    let rendered = serde_json::to_string_pretty(&root).map_err(|error| error.to_string())?;
    write_atomic_text(path, &format!("{rendered}\n"))?;
    Ok(true)
}

pub fn repair_client(target: McpClientTarget, cli_path: &str) -> Result<InstallOutcome, String> {
    let path = target
        .config_path()
        .ok_or_else(|| "could not determine home/config directory".to_string())?;
    repair_client_at(target, &path, cli_path)
}

pub fn repair_client_at(
    target: McpClientTarget,
    path: &Path,
    cli_path: &str,
) -> Result<InstallOutcome, String> {
    let status = detect_client_status_at(target, path, cli_path);
    match status.state {
        InstallState::Installed { .. } => Ok(InstallOutcome {
            target,
            config_path: path.to_path_buf(),
            backup_path: None,
            already_current: true,
        }),
        InstallState::StalePath { .. } | InstallState::NotInstalled => {
            install_client_at(target, path, cli_path)
        }
        InstallState::ConfigUnreadable { error } => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_names_round_trip_for_all_clients() {
        assert_eq!(McpClientTarget::all().len(), 9);
        for &target in McpClientTarget::all() {
            assert_eq!(
                McpClientTarget::from_cli_name(target.cli_name()),
                Some(target)
            );
            assert!(!target.display_name().is_empty());
        }
        assert_eq!(
            McpClientTarget::from_cli_name("vs-code"),
            Some(McpClientTarget::VsCode)
        );
        assert_eq!(McpClientTarget::from_cli_name("unknown"), None);
    }

    #[test]
    fn install_detect_repair_uninstall_for_all_formats() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            (McpClientTarget::ClaudeDesktop, "claude.json", "mcpServers"),
            (McpClientTarget::VsCode, "vscode.json", "servers"),
            (McpClientTarget::Zed, "zed.json", "context_servers"),
            (McpClientTarget::OpenCode, "opencode.json", "mcp"),
        ];

        for (target, file, key) in cases {
            let path = dir.path().join(file);
            // Pre-populate with another server and unrelated key to ensure preservation.
            std::fs::write(
                &path,
                format!(r#"{{"theme":"dark","{key}":{{"other":{{"command":"x"}}}}}}"#),
            )
            .unwrap();

            assert_eq!(
                detect_client_status_at(target, &path, "/bin/sqlly-cli").state,
                InstallState::NotInstalled
            );

            let outcome = install_client_at(target, &path, "/old/sqlly-cli").unwrap();
            assert!(outcome.backup_path.as_ref().is_some_and(|p| p.exists()));
            assert!(!outcome.already_current);

            assert_eq!(
                detect_client_status_at(target, &path, "/new/sqlly-cli").state,
                InstallState::StalePath {
                    configured_command: "/old/sqlly-cli".into(),
                    expected_command: "/new/sqlly-cli".into(),
                }
            );

            let repaired = repair_client_at(target, &path, "/new/sqlly-cli").unwrap();
            assert!(!repaired.already_current);
            assert_eq!(
                detect_client_status_at(target, &path, "/new/sqlly-cli").state,
                InstallState::Installed {
                    command: "/new/sqlly-cli".into(),
                }
            );

            let noop_repair = repair_client_at(target, &path, "/new/sqlly-cli").unwrap();
            assert!(noop_repair.already_current);

            // Verify unrelated keys and sibling servers survived.
            let parsed: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(parsed["theme"], "dark");
            assert!(parsed[key]["other"].is_object());
            assert!(parsed[key]["sqlly"].is_object());

            assert!(uninstall_client_at(target, &path).unwrap());
            assert!(!uninstall_client_at(target, &path).unwrap());
            assert_eq!(
                detect_client_status_at(target, &path, "/new/sqlly-cli").state,
                InstallState::NotInstalled
            );
            let after_uninstall: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert!(after_uninstall[key]["other"].is_object());
            assert!(after_uninstall[key].get("sqlly").is_none());
        }
    }

    #[test]
    fn exact_schema_shapes_match_client_specs() {
        let dir = tempfile::tempdir().unwrap();

        let zed_path = dir.path().join("zed.json");
        install_client_at(McpClientTarget::Zed, &zed_path, "/usr/bin/sqlly-cli").unwrap();
        let zed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&zed_path).unwrap()).unwrap();
        assert_eq!(
            zed["context_servers"]["sqlly"],
            serde_json::json!({
                "command": {
                    "path": "/usr/bin/sqlly-cli",
                    "args": ["mcp"],
                    "env": {}
                }
            })
        );

        let oc_path = dir.path().join("opencode.json");
        install_client_at(McpClientTarget::OpenCode, &oc_path, "/usr/bin/sqlly-cli").unwrap();
        let oc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&oc_path).unwrap()).unwrap();
        assert_eq!(
            oc["mcp"]["sqlly"],
            serde_json::json!({
                "type": "local",
                "command": ["/usr/bin/sqlly-cli", "mcp"],
                "enabled": true
            })
        );

        let vs_path = dir.path().join("vscode.json");
        install_client_at(McpClientTarget::VsCode, &vs_path, "/usr/bin/sqlly-cli").unwrap();
        let vs: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&vs_path).unwrap()).unwrap();
        assert_eq!(
            vs["servers"]["sqlly"],
            serde_json::json!({
                "type": "stdio",
                "command": "/usr/bin/sqlly-cli",
                "args": ["mcp"]
            })
        );
    }

    #[test]
    fn codex_toml_install_repair_uninstall_keeps_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# my settings\nmodel = \"x\" # keep\n\n[mcp_servers.other]\ncommand = \"npx\"\n\n[features]\nfoo = true\n";
        std::fs::write(&path, original).unwrap();
        let target = McpClientTarget::Codex;
        let state = |cli: &str| detect_client_status_at(target, &path, cli).state;

        assert_eq!(state("/old/sqlly-cli"), InstallState::NotInstalled);
        let outcome = install_client_at(target, &path, "/old/sqlly-cli").unwrap();
        assert_eq!(
            std::fs::read_to_string(outcome.backup_path.unwrap()).unwrap(),
            original
        );
        assert!(matches!(
            state("/new/sqlly-cli"),
            InstallState::StalePath { .. }
        ));

        // Options the user adds to the entry survive a repair.
        let edited = std::fs::read_to_string(&path).unwrap().replace(
            "[mcp_servers.sqlly]\n",
            "[mcp_servers.sqlly]\nstartup_timeout_sec = 20\n",
        );
        std::fs::write(&path, edited).unwrap();
        repair_client_at(target, &path, "/new/sqlly-cli").unwrap();
        assert!(matches!(
            state("/new/sqlly-cli"),
            InstallState::Installed { .. }
        ));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("startup_timeout_sec = 20"), "{text}");
        assert!(text.contains("args = [\"mcp\"]"), "{text}");
        assert!(text.contains("model = \"x\" # keep"), "{text}");

        assert!(uninstall_client_at(target, &path).unwrap());
        assert!(!uninstall_client_at(target, &path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn codex_install_creates_escapes_and_never_overwrites_a_broken_config() {
        let dir = tempfile::tempdir().unwrap();
        let target = McpClientTarget::Codex;
        let cli = r"C:\Program Files\SQLLY\sqlly-cli.exe";
        let fresh = dir.path().join("new").join("config.toml");
        install_client_at(target, &fresh, cli).unwrap();
        assert_eq!(
            detect_client_status_at(target, &fresh, cli).state,
            InstallState::Installed {
                command: cli.into()
            }
        );

        let inline = dir.path().join("inline.toml");
        std::fs::write(&inline, "mcp_servers = { other = { command = \"x\" } }\n").unwrap();
        install_client_at(target, &inline, cli).unwrap();
        assert!(matches!(
            detect_client_status_at(target, &inline, cli).state,
            InstallState::Installed { .. }
        ));

        let broken = dir.path().join("broken.toml");
        std::fs::write(&broken, "[mcp_servers\n").unwrap();
        assert!(matches!(
            detect_client_status_at(target, &broken, cli).state,
            InstallState::ConfigUnreadable { .. }
        ));
        assert!(install_client_at(target, &broken, cli).is_err());
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), "[mcp_servers\n");
    }

    #[cfg(unix)]
    #[test]
    fn install_keeps_private_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        for target in [McpClientTarget::Codex, McpClientTarget::ClaudeCode] {
            let path = dir.path().join(target.cli_name());
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            install_client_at(target, &path, "/bin/sqlly-cli").unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
