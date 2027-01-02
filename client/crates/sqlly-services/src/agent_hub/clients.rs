//! What to paste into each client. The key is never part of the text: every
//! client reads it from the environment.

use super::store::KEY_ENV;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    ClaudeCode,
    Codex,
    Cursor,
    ChatGpt,
    Other,
}

impl Client {
    pub const ALL: [Client; 5] = [
        Client::ClaudeCode,
        Client::Codex,
        Client::Cursor,
        Client::ChatGpt,
        Client::Other,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::ChatGpt => "chatgpt",
            Self::Other => "other",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Cursor => "Cursor",
            Self::ChatGpt => "ChatGPT",
            Self::Other => "MCP",
        }
    }

    /// The file the text belongs in; `None` when it is a command.
    pub fn file(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode => Some(".mcp.json"),
            Self::Codex => Some("~/.codex/config.toml"),
            Self::Cursor => Some(".cursor/mcp.json"),
            Self::ChatGpt | Self::Other => None,
        }
    }

    pub fn setup(self, url: &str) -> String {
        match self {
            Self::ClaudeCode => http_entry(url, Some("http"), &format!("${{{KEY_ENV}}}")),
            Self::Cursor => http_entry(url, None, &format!("${{env:{KEY_ENV}}}")),
            Self::Codex => {
                format!("[mcp_servers.sqlly]\nurl = \"{url}\"\nbearer_token_env_var = \"{KEY_ENV}\"\n")
            }
            // ChatGPT reaches a local server through OpenAI's tunnel client,
            // which starts it over stdio.
            Self::ChatGpt => "tunnel-client init --sample sample_mcp_stdio_local --profile sqlly --tunnel-id YOUR_TUNNEL_ID --mcp-command \"sqlly-cli mcp\"\ntunnel-client doctor --profile sqlly --explain\ntunnel-client run --profile sqlly\n"
                .to_string(),
            Self::Other => format!("{url}\nAuthorization: Bearer ${KEY_ENV}\n"),
        }
    }
}

fn http_entry(url: &str, kind: Option<&str>, key: &str) -> String {
    let mut server = serde_json::Map::new();
    if let Some(kind) = kind {
        server.insert("type".into(), kind.into());
    }
    server.insert("url".into(), url.into());
    server.insert(
        "headers".into(),
        serde_json::json!({ "Authorization": format!("Bearer {key}") }),
    );
    let entry = serde_json::json!({ "mcpServers": { "sqlly": server } });
    format!("{entry:#}\n")
}
