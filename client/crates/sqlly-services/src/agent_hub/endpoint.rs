//! The one local address every keyed agent connects to, and whether something
//! is listening there now.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::mcp::heartbeat::write_private_atomic;

pub const DEFAULT_PORT: u16 = 47811;
/// The server writes its status every five seconds.
const STALE_SECS: i64 = 15;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub url: String,
    pub pid: u32,
    pub seen_at: DateTime<Utc>,
}

pub fn url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp")
}

fn path(dir: &Path) -> PathBuf {
    dir.join("endpoint.json")
}

pub fn announce(dir: &Path, url: &str, now: DateTime<Utc>) -> Result<(), String> {
    let status = Status {
        url: url.to_string(),
        pid: std::process::id(),
        seen_at: now,
    };
    let bytes = serde_json::to_vec(&status).map_err(|error| error.to_string())?;
    write_private_atomic(&path(dir), &bytes)
}

/// Forget the status, unless another server has written its own since.
pub fn withdraw(dir: &Path) {
    let own = std::fs::read_to_string(path(dir))
        .ok()
        .and_then(|text| serde_json::from_str::<Status>(&text).ok())
        .is_some_and(|status| status.pid == std::process::id());
    if own {
        let _ = std::fs::remove_file(path(dir));
    }
}

/// The endpoint, when it is running.
pub fn running(dir: &Path, now: DateTime<Utc>) -> Option<Status> {
    let text = std::fs::read_to_string(path(dir)).ok()?;
    let status: Status = serde_json::from_str(&text).ok()?;
    let age = now.signed_duration_since(status.seen_at).num_seconds();
    (-STALE_SECS..=STALE_SECS).contains(&age).then_some(status)
}
