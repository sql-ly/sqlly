//! The keys on this computer, in one owner-only file. Only digests are in it.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::key::{AgentKey, AgentScope, KEY_PREFIX, KeyStatus, hash_secret, new_secret};
use crate::mcp::heartbeat::write_private_atomic;

/// Where an agent started by a client finds its key.
pub const KEY_ENV: &str = "SQLLY_AGENT_KEY";
const DIR_ENV: &str = "SQLLY_AGENT_HUB_DIR";
const MAX_NAME_CHARS: usize = 60;
const MAX_KEYS: usize = 500;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubFile {
    /// Turn away every agent that has no key.
    #[serde(default)]
    pub require_key: bool,
    #[serde(default)]
    pub keys: Vec<AgentKey>,
}

#[derive(Debug, Clone)]
pub struct HubStore {
    dir: PathBuf,
}

impl Default for HubStore {
    fn default() -> Self {
        let dir = std::env::var_os(DIR_ENV).map_or_else(
            || {
                dirs::data_dir()
                    .unwrap_or_default()
                    .join("SQLLY")
                    .join("agent-hub")
            },
            PathBuf::from,
        );
        Self { dir }
    }
}

/// The two values stand in constant time, whatever they are.
fn same_digest(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

fn checked_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("give the key a name".into());
    }
    if name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(format!(
            "a key name is one line of at most {MAX_NAME_CHARS} characters"
        ));
    }
    Ok(name.to_string())
}

fn usable(key: &AgentKey, now: DateTime<Utc>) -> Result<(), String> {
    match key.status(now) {
        KeyStatus::Active => Ok(()),
        KeyStatus::Expired => Err(format!(
            "refused: the agent key {} has expired; the user can extend it in SQLLY ▸ Agent Hub",
            key.label()
        )),
        KeyStatus::Revoked => Err(format!(
            "refused: the agent key {} was revoked",
            key.label()
        )),
    }
}

impl HubStore {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self) -> PathBuf {
        self.dir.join("keys.json")
    }

    /// A file that is there but cannot be read is an error, never "no keys":
    /// that would also forget that keys are required.
    pub fn load(&self) -> Result<HubFile, String> {
        match std::fs::read_to_string(self.path()) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|error| format!("the agent keys could not be read: {error}")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HubFile::default()),
            Err(error) => Err(format!("the agent keys could not be read: {error}")),
        }
    }

    /// Change the file while no other process does.
    fn update<T>(
        &self,
        change: impl FnOnce(&mut HubFile) -> Result<T, String>,
    ) -> Result<T, String> {
        let _lock = lock(&self.dir.join("keys.lock"))?;
        let mut file = self.load()?;
        let out = change(&mut file)?;
        let bytes = serde_json::to_vec_pretty(&file).map_err(|error| error.to_string())?;
        write_private_atomic(&self.path(), &bytes)?;
        Ok(out)
    }

    fn change_key<T>(
        &self,
        id: Uuid,
        change: impl FnOnce(&mut AgentKey) -> Result<T, String>,
    ) -> Result<T, String> {
        self.update(|file| {
            let key = file
                .keys
                .iter_mut()
                .find(|key| key.id == id)
                .ok_or("no agent key with that id")?;
            change(key)
        })
    }

    /// Issue a key. The text is returned here and nowhere else.
    pub fn create(
        &self,
        name: &str,
        scope: AgentScope,
        expires_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<(AgentKey, String), String> {
        let name = checked_name(name)?;
        if let Some(problem) = scope.problem() {
            return Err(problem);
        }
        if expires_at.is_some_and(|at| at <= now) {
            return Err("the end date is in the past".into());
        }
        let secret = new_secret();
        let key = AgentKey {
            id: Uuid::new_v4(),
            name,
            hash: secret.hash,
            hint: secret.hint,
            created_at: now,
            expires_at,
            revoked_at: None,
            scope,
        };
        self.update(|file| {
            if file.keys.len() >= MAX_KEYS {
                return Err(format!("{MAX_KEYS} keys are stored; delete some first"));
            }
            file.keys.push(key.clone());
            Ok(())
        })?;
        Ok((key, secret.text))
    }

    pub fn edit(
        &self,
        id: Uuid,
        name: &str,
        scope: AgentScope,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<AgentKey, String> {
        let name = checked_name(name)?;
        if let Some(problem) = scope.problem() {
            return Err(problem);
        }
        self.change_key(id, |key| {
            if key.revoked_at.is_some() {
                return Err("a revoked key cannot be changed; create a new one".into());
            }
            key.name = name;
            key.scope = scope;
            key.expires_at = expires_at;
            Ok(key.clone())
        })
    }

    /// Replace the secret and keep the scope. Sessions opened with the old
    /// one end.
    pub fn renew(&self, id: Uuid) -> Result<(AgentKey, String), String> {
        let secret = new_secret();
        let key = self.change_key(id, |key| {
            if key.revoked_at.is_some() {
                return Err("a revoked key cannot be renewed; create a new one".into());
            }
            key.hash = secret.hash;
            key.hint = secret.hint;
            Ok(key.clone())
        })?;
        Ok((key, secret.text))
    }

    /// Final. Call [`withdraw_changes`] after it.
    pub fn revoke(&self, id: Uuid, now: DateTime<Utc>) -> Result<AgentKey, String> {
        self.change_key(id, |key| {
            key.revoked_at.get_or_insert(now);
            Ok(key.clone())
        })
    }

    /// Forget a revoked or expired key. Its activity stays in the log.
    pub fn delete(&self, id: Uuid, now: DateTime<Utc>) -> Result<(), String> {
        self.update(|file| {
            let at = file
                .keys
                .iter()
                .position(|key| key.id == id)
                .ok_or("no agent key with that id")?;
            if file.keys[at].status(now) == KeyStatus::Active {
                return Err("revoke the key first".into());
            }
            file.keys.remove(at);
            Ok(())
        })?;
        super::usage::forget(&self.dir, id);
        Ok(())
    }

    pub fn set_require_key(&self, require: bool) -> Result<(), String> {
        self.update(|file| {
            file.require_key = require;
            Ok(())
        })
    }

    /// The key a client presented.
    pub fn authenticate(&self, secret: &str, now: DateTime<Utc>) -> Result<AgentKey, String> {
        let unknown = || "refused: unknown agent key".to_string();
        if !secret.trim().starts_with(KEY_PREFIX) {
            return Err(unknown());
        }
        let hash = hash_secret(secret);
        let key = self
            .load()?
            .keys
            .into_iter()
            .find(|key| same_digest(&key.hash, &hash))
            .ok_or_else(unknown)?;
        usable(&key, now)?;
        Ok(key)
    }

    /// The key as it is now, for a session opened with the secret behind
    /// `hash`: revoked, expired, deleted and renewed keys are refused.
    pub fn current(&self, id: Uuid, hash: &str, now: DateTime<Utc>) -> Result<AgentKey, String> {
        let key = self
            .load()
            .map_err(|error| format!("refused: {error}"))?
            .keys
            .into_iter()
            .find(|key| key.id == id)
            .ok_or("refused: this agent key was deleted")?;
        usable(&key, now)?;
        if !same_digest(&key.hash, hash) {
            return Err("refused: this agent key was renewed; use the new one".into());
        }
        Ok(key)
    }

    /// Whether a change proposed with key `id` for `connection` may still be
    /// approved.
    pub fn may_still_change(
        &self,
        id: Uuid,
        connection: Uuid,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let file = self.load()?;
        let key = file
            .keys
            .iter()
            .find(|key| key.id == id)
            .ok_or("refused: the agent key behind this change was deleted")?;
        usable(key, now)?;
        if !key.scope.propose_changes {
            return Err("refused: this agent key may no longer propose changes".into());
        }
        if !key.scope.allows_connection(connection) {
            return Err("refused: this agent key may no longer use this connection".into());
        }
        Ok(())
    }
}

/// Drop the changes a key proposed that nobody has decided on yet, and say how
/// many there were.
pub fn withdraw_changes(key: Uuid) -> usize {
    use crate::mcp::proposals::{ProposalStatus, list_pending, update_status};
    let waiting = list_pending().unwrap_or_default();
    waiting
        .iter()
        .filter(|proposal| proposal.agent_key == Some(key))
        .filter(|proposal| {
            let note = Some("the agent's key was revoked".to_string());
            update_status(proposal.id, ProposalStatus::Rejected, note).is_ok()
        })
        .count()
}

/// Holds `path` for this process until dropped. A crashed holder lets go.
pub(super) fn lock(path: &Path) -> Result<std::fs::File, String> {
    let fail = |error: std::io::Error| format!("the agent hub folder is not writable: {error}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(fail)?;
    file.lock().map_err(fail)?;
    Ok(file)
}
