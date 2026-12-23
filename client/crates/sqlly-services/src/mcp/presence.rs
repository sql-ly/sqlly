//! Which MCP clients are connected right now.
//!
//! Each `sqlly-cli mcp` process keeps one small file fresh while a client is
//! connected and removes it on exit. The app lists the fresh ones; a process
//! that was killed simply goes stale.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::mcp::heartbeat::{DEFAULT_STALE_AFTER, write_private_atomic};
use crate::mcp::proposals::proposals_dir;

/// Files left by killed processes are deleted once they are this old.
const PRUNE_AFTER: Duration = Duration::from_secs(60 * 60);
const MAX_NAME_CHARS: usize = 40;

#[derive(Debug, Serialize, Deserialize)]
struct Presence {
    client: String,
    updated_at: u64,
}

fn clients_dir() -> PathBuf {
    // Beside the proposals rather than among them.
    let mut name = proposals_dir().into_os_string();
    name.push("-clients");
    PathBuf::from(name)
}

fn presence_path(dir: &Path, id: Uuid) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn unix_secs(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Name to show for the `clientInfo.name` a client reports about itself.
fn display_name(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude-code" => "Claude Code".into(),
        "claude-ai" => "Claude Desktop".into(),
        "codex-mcp-client" => "Codex".into(),
        "opencode" => "OpenCode".into(),
        "cursor-vscode" => "Cursor".into(),
        _ => raw
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_NAME_CHARS)
            .collect(),
    }
}

/// Marks `client` as connected through the server process `id`.
pub fn announce(id: Uuid, client: &str) -> Result<(), String> {
    announce_in(&clients_dir(), id, client, SystemTime::now())
}

pub fn announce_in(dir: &Path, id: Uuid, client: &str, now: SystemTime) -> Result<(), String> {
    let presence = Presence {
        client: client.to_string(),
        updated_at: unix_secs(now),
    };
    let json = serde_json::to_vec(&presence).map_err(|error| error.to_string())?;
    write_private_atomic(&presence_path(dir, id), &json)
}

/// Marks the server process `id` as disconnected.
pub fn withdraw(id: Uuid) {
    withdraw_in(&clients_dir(), id);
}

pub fn withdraw_in(dir: &Path, id: Uuid) {
    let _ = std::fs::remove_file(presence_path(dir, id));
}

/// Display names of the connected clients, sorted, one per connection.
pub fn list_connected() -> Vec<String> {
    list_connected_in(&clients_dir(), SystemTime::now())
}

pub fn list_connected_in(dir: &Path, now: SystemTime) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let now = unix_secs(now);
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(presence) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Presence>(&bytes).ok())
        else {
            continue;
        };
        let age = now.saturating_sub(presence.updated_at);
        if age <= DEFAULT_STALE_AFTER.as_secs() {
            names.push(display_name(&presence.client));
        } else if age > PRUNE_AFTER.as_secs() {
            let _ = std::fs::remove_file(&path);
        }
    }
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connected_clients_appear_go_stale_and_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("clients");
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert!(list_connected_in(&dir, t0).is_empty());

        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        announce_in(&dir, a, "opencode", t0).unwrap();
        announce_in(&dir, b, "claude-code", t0).unwrap();
        assert_eq!(list_connected_in(&dir, t0), ["Claude Code", "OpenCode"]);

        withdraw_in(&dir, b);
        assert_eq!(list_connected_in(&dir, t0), ["OpenCode"]);

        let stale = t0 + DEFAULT_STALE_AFTER + Duration::from_secs(1);
        assert!(list_connected_in(&dir, stale).is_empty());
        assert!(presence_path(&dir, a).exists());
        list_connected_in(&dir, t0 + PRUNE_AFTER + Duration::from_secs(1));
        assert!(!presence_path(&dir, a).exists());
    }

    #[test]
    fn unknown_client_names_are_cleaned_and_shortened() {
        assert_eq!(display_name(" my\nagent "), "myagent");
        assert_eq!(display_name(&"x".repeat(500)).len(), MAX_NAME_CHARS);
    }
}
