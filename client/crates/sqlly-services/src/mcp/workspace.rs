use crate::mcp::policy::read_object;
use crate::mcp::table_policy::{TablePolicy, matches_glob};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const WORKSPACE_CONFIG_FILENAME: &str = ".sqlly-mcp.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkspaceMcpConfig {
    #[serde(default)]
    pub connections: Vec<String>,
    #[serde(default)]
    pub default_connection: Option<String>,
    #[serde(default)]
    pub deny_connections: Vec<String>,
    #[serde(default)]
    pub read_only: Option<bool>,
    #[serde(default)]
    pub table_policy: Option<TablePolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResolvedWorkspace {
    pub root: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub config: WorkspaceMcpConfig,
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses an MCP root URI (`file:///...`, including Windows `file:///C:/...`
/// and percent-encoded paths like `%20`) or a plain filesystem path.
pub fn parse_root_uri(uri: &str) -> Option<PathBuf> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed
        .strip_prefix("file://")
        .or_else(|| trimmed.strip_prefix("FILE://"))
    {
        let without_host = rest
            .strip_prefix("localhost")
            .or_else(|| rest.strip_prefix("LOCALHOST"))
            .unwrap_or(rest);
        let decoded = percent_decode(without_host);
        if decoded.is_empty() {
            return None;
        }
        // Handle Windows drive paths encoded as `/C:/Users/...`.
        let bytes = decoded.as_bytes();
        let normalized = if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            &decoded[1..]
        } else {
            decoded.as_str()
        };
        return Some(PathBuf::from(normalized));
    }

    // Reject other URI schemes (http://, https://, ssh://, etc.).
    if trimmed.contains("://") {
        return None;
    }

    Some(PathBuf::from(trimmed))
}

/// Walks each root directory looking for `.sqlly-mcp.json`, returning the first
/// valid configuration found.
pub fn load_workspace_from_roots(roots: &[PathBuf]) -> ResolvedWorkspace {
    for root in roots {
        let candidate = root.join(WORKSPACE_CONFIG_FILENAME);
        use std::io::ErrorKind::{NotADirectory, NotFound};
        if std::fs::symlink_metadata(&candidate)
            .is_err_and(|error| matches!(error.kind(), NotFound | NotADirectory))
        {
            continue;
        }
        let read = std::fs::read(&candidate).map_err(|error| error.to_string());
        let read = read.and_then(|bytes| read_object::<WorkspaceMcpConfig>(&bytes));
        // Its lists count, so without them no table is allowed.
        let config = read.unwrap_or_else(|why| {
            tracing::warn!(file = %candidate.display(), %why, "cannot read the workspace settings");
            WorkspaceMcpConfig {
                table_policy: Some(TablePolicy::of_unreadable(&candidate)),
                ..WorkspaceMcpConfig::default()
            }
        });
        return ResolvedWorkspace {
            root: Some(root.clone()),
            config_path: Some(candidate),
            config,
        };
    }

    ResolvedWorkspace {
        root: roots.first().cloned(),
        config_path: None,
        config: WorkspaceMcpConfig::default(),
    }
}

impl ResolvedWorkspace {
    /// Returns whether a connection name is permitted by the workspace config.
    /// Matching is case-insensitive (and supports `*`/`?` globs). Deny always
    /// wins; if `connections` is non-empty, `name` must match at least one.
    pub fn allows_connection_name(&self, name: &str) -> bool {
        if self
            .config
            .deny_connections
            .iter()
            .any(|pat| !pat.trim().is_empty() && matches_glob(pat.trim(), name))
        {
            return false;
        }
        if self.config.connections.is_empty() {
            return true;
        }
        self.config
            .connections
            .iter()
            .any(|pat| !pat.trim().is_empty() && matches_glob(pat.trim(), name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_root_uri_handles_unix_windows_percent_and_plain() {
        assert_eq!(
            parse_root_uri("file:///Users/alice/my%20project"),
            Some(PathBuf::from("/Users/alice/my project"))
        );
        assert_eq!(
            parse_root_uri("file:///C:/Users/alice/repo"),
            Some(PathBuf::from("C:/Users/alice/repo"))
        );
        assert_eq!(
            parse_root_uri("file://localhost/tmp/work"),
            Some(PathBuf::from("/tmp/work"))
        );
        assert_eq!(
            parse_root_uri("/plain/path"),
            Some(PathBuf::from("/plain/path"))
        );
        assert_eq!(parse_root_uri("https://example.com/repo"), None);
        assert_eq!(parse_root_uri("   "), None);
    }

    #[test]
    fn load_workspace_finds_config_and_enforces_connection_rules() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let cfg_path = dir2.path().join(WORKSPACE_CONFIG_FILENAME);
        std::fs::write(
            &cfg_path,
            r#"{
                "connections": ["dev-db", "staging-*"],
                "default_connection": "dev-db",
                "deny_connections": ["staging-secret", "prod-*"],
                "read_only": true,
                "table_policy": { "allow": ["public.*"], "deny": ["public.secrets"] }
            }"#,
        )
        .unwrap();

        let ws = load_workspace_from_roots(&[dir1.path().to_path_buf(), dir2.path().to_path_buf()]);
        assert_eq!(ws.root.as_deref(), Some(dir2.path()));
        assert_eq!(ws.config_path.as_deref(), Some(cfg_path.as_path()));
        assert_eq!(ws.config.default_connection.as_deref(), Some("dev-db"));
        assert_eq!(ws.config.read_only, Some(true));
        assert!(ws.allows_connection_name("DEV-DB"));
        assert!(ws.allows_connection_name("staging-eu"));
        assert!(!ws.allows_connection_name("staging-secret"));
        assert!(!ws.allows_connection_name("prod-main"));
        assert!(!ws.allows_connection_name("other"));
    }

    #[test]
    fn empty_workspace_allows_all_connections() {
        let dir = tempfile::tempdir().unwrap();
        let ws = load_workspace_from_roots(&[dir.path().to_path_buf()]);
        assert!(ws.config_path.is_none());
        assert!(ws.allows_connection_name("anything"));
    }

    #[test]
    fn a_workspace_file_that_cannot_be_read_allows_no_table() {
        let dir = tempfile::tempdir().unwrap();
        let roots = [dir.path().to_path_buf()];
        let file = dir.path().join(WORKSPACE_CONFIG_FILENAME);
        for text in [
            "",
            "{",
            "[]",
            r#"{"table_policy": {"deny": ["hr"]"#,
            r#"{"table_policy": 1}"#,
        ] {
            std::fs::write(&file, text).unwrap();
            let lists = load_workspace_from_roots(&roots).config.table_policy;
            let both = TablePolicy::default().merge(&lists.unwrap());
            let why = both.readable().unwrap_err();
            assert!(why.contains(WORKSPACE_CONFIG_FILENAME), "{why}");
            assert!(!both.allows_table(None, "orders"));
        }
        std::fs::write(&file, "{}").unwrap();
        let read = load_workspace_from_roots(&roots).config;
        assert_eq!(read, WorkspaceMcpConfig::default());
    }

    /// Valid JSON: an unknown value closes the tables, an unknown field does
    /// not matter.
    #[test]
    fn an_unknown_value_is_not_an_unknown_field() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(WORKSPACE_CONFIG_FILENAME);
        let load = |text: &str| {
            std::fs::write(&file, text).unwrap();
            load_workspace_from_roots(&[dir.path().to_path_buf()]).config
        };
        let config = load(r#"{"read_only": "mostly", "table_policy": {"deny": ["hr"]}}"#);
        let why = config.table_policy.unwrap().readable().unwrap_err();
        assert!(why.contains(file.to_str().unwrap()), "{why}");

        let config =
            load(r#"{"later": 1, "read_only": true, "table_policy": {"deny": ["hr"], "x": 1}}"#);
        assert_eq!(config.read_only, Some(true));
        let lists = config.table_policy.unwrap();
        lists.readable().unwrap();
        assert_eq!(lists.deny, ["hr"]);
    }
}
