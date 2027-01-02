//! What a release holds back does not start from the command line either.

mod own_audit_folder;

use std::process::{Command, Stdio};

use sqlly_core::release::{Feature, is_released};

/// Standard input is closed, so a server that does start ends at once.
#[test]
fn mcp_serves_agent_hub_only_when_it_is_released() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data").join("SQLLY");
    let output = Command::new(env!("CARGO_BIN_EXE_sqlly-cli"))
        .args(["mcp", "--agent-hub-port", "0"])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("SQLLY_AGENT_HUB_DIR", data.join("agent-hub"))
        .env("SQLLY_MCP_STORE_PATH", data.join("connections.json"))
        .env("SQLLY_MCP_POLICY_PATH", data.join("mcp-policy.json"))
        .env("SQLLY_MCP_PROPOSALS_DIR", data.join("mcp-proposals"))
        .env("SQLLY_MCP_AUDIT_DIR", data.join("mcp-audit"))
        .env("SQLLY_MCP_SETTINGS_DIR", &data)
        .env("SQLLY_MCP_MEMORY_PATH", data.join("mcp-memory.json"))
        .stdin(Stdio::null())
        .output()
        .expect("run sqlly-cli");
    let said = String::from_utf8_lossy(&output.stderr);
    let released = is_released(Feature::AgentHub);
    assert_eq!(output.status.success(), released, "{said}");
    assert_eq!(said.contains("is listening on"), released, "{said}");
}
