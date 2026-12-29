//! The local record of runs: an append-only history, and the previous values
//! needed for undo.
//!
//! `history.jsonl` holds one line per event; each line carries the digest of
//! the line before it, so an edited or missing line in the middle shows up.
//! It holds statements but no row values. The values live in one encrypted
//! file per run; the key stays in the credential store.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::catalog::hex::encode_lower;
use super::dialect::ColumnShape;
use super::identity::{ChangeSecrets, records_key};
use super::request::{
    Change, ChangeRequest, EffectKind, EffectRow, Source, Target, Warning, digest_parts, now,
};
use super::{ChangeResult, refuse, storage};

const MAGIC: &[u8; 5] = b"SQCI1";
const NONCE: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryEvent {
    /// Written just before the commit. Without a later event the outcome is
    /// not known.
    Started,
    Committed,
    RolledBack,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub at: DateTime<Utc>,
    pub event: HistoryEvent,
    pub run: Uuid,
    pub request: Uuid,
    pub author: String,
    pub author_key: String,
    pub approver: Option<String>,
    pub ran_by: String,
    pub reason: String,
    pub ticket: Option<String>,
    pub target: Target,
    /// The statement, or empty for an undo.
    pub statement: String,
    /// The run this one undoes.
    pub undoes: Option<Uuid>,
    pub kind: EffectKind,
    pub rows: u64,
    pub detail: String,
    /// Whether the database itself said that the run's transaction was
    /// committed. A later look at the rows must not contradict it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<bool>,
    /// The database said two opposite things about it, so nothing later can
    /// settle the outcome.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub contradicted: bool,
    /// What the reviewer was told about effects outside the reviewed rows.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "known_warnings"
    )]
    pub warnings: Vec<Warning>,
    /// Digest of the previous line.
    pub previous: String,
}

/// A kind of warning from a newer version must not make the history look
/// damaged.
fn known_warnings<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<Warning>, D::Error> {
    let found = Vec::<serde_json::Value>::deserialize(from)?;
    let known = |value| serde_json::from_value(value).unwrap_or(Warning::Unrecognized);
    Ok(found.into_iter().map(known).collect())
}

/// Everything needed to put a run's rows back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunImages {
    pub run: Uuid,
    pub request: Uuid,
    pub target: Target,
    pub kind: EffectKind,
    pub key_columns: Vec<String>,
    pub columns: Vec<ColumnShape>,
    pub changed: Vec<String>,
    /// Where the new values came from: a copy of a masked value stays masked
    /// when it is undone. Missing is not known.
    #[serde(default)]
    pub sources: Option<Vec<Source>>,
    /// The columns masked at the time of the run. They stay so when the
    /// connection with their masks is gone. Missing is not known.
    #[serde(default)]
    pub hidden: Option<Vec<String>>,
    /// `after` holds what was really stored, read back before the commit.
    pub rows: Vec<EffectRow>,
}

/// One run as the history shows it: its events folded together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub last: HistoryEntry,
    pub undone_by: Option<Uuid>,
}

pub struct ChangeStore {
    root: PathBuf,
    secrets: Box<dyn ChangeSecrets>,
}

/// Held for a whole run: one change at a time on this computer.
pub struct RunLock(#[allow(dead_code)] File);

/// Writes a file only its owner can read, all at once.
pub(super) fn write_private(path: &Path, bytes: &[u8]) -> ChangeResult<()> {
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty());
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", Uuid::new_v4()));
    let written = (|| {
        if let Some(folder) = folder {
            std::fs::create_dir_all(folder)?;
        }
        let mut options = private_options();
        let mut file = options.create_new(true).write(true).open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        #[cfg(unix)]
        if let Some(folder) = folder {
            File::open(folder)?.sync_all()?;
        }
        Ok::<(), std::io::Error>(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map_err(storage)
}

fn private_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

impl ChangeStore {
    pub fn new(root: PathBuf, secrets: Box<dyn ChangeSecrets>) -> Self {
        ChangeStore { root, secrets }
    }

    /// The store in SQLLY's data folder, with keys in the credential store.
    pub fn open_default() -> Self {
        let root = std::env::var_os("SQLLY_CHANGE_HISTORY_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::data_dir().map(|dir| dir.join("SQLLY").join("change-history")))
            .unwrap_or_else(|| PathBuf::from("change-history"));
        Self::new(root, Box::new(super::identity::KeyringSecrets))
    }

    pub fn secrets(&self) -> &dyn ChangeSecrets {
        self.secrets.as_ref()
    }

    pub fn people_path(&self) -> PathBuf {
        self.root.join("people.json")
    }

    fn name_path(&self) -> PathBuf {
        self.root.join("my-name.txt")
    }

    /// The name this person signs with; empty before it was set.
    pub fn my_name(&self) -> String {
        std::fs::read_to_string(self.name_path())
            .map(|name| name.trim().to_string())
            .unwrap_or_default()
    }

    pub fn set_my_name(&self, name: &str) -> ChangeResult<()> {
        write_private(&self.name_path(), name.trim().as_bytes())
    }

    pub fn lock_for_run(&self) -> ChangeResult<RunLock> {
        std::fs::create_dir_all(&self.root).map_err(storage)?;
        let file = private_options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.root.join("run.lock"))
            .map_err(storage)?;
        match file.try_lock() {
            Ok(()) => Ok(RunLock(file)),
            Err(std::fs::TryLockError::WouldBlock) => Err(refuse(
                "services.data_change.errors.busy",
                "Another change is running on this computer. Wait for it to finish",
            )),
            Err(std::fs::TryLockError::Error(error)) => Err(storage(error)),
        }
    }

    fn history_path(&self) -> PathBuf {
        self.root.join("history.jsonl")
    }

    fn lines(&self) -> ChangeResult<Vec<String>> {
        match std::fs::read_to_string(self.history_path()) {
            Ok(text) => Ok(text.lines().map(str::to_string).collect()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(storage(error)),
        }
    }

    fn line_digest(line: &str) -> String {
        encode_lower(&digest_parts("sqlly change history v1", line.as_bytes()))
    }

    /// Appends one event and flushes it to disk before returning. Callers
    /// hold the run lock.
    pub(super) fn append(&self, mut entry: HistoryEntry) -> ChangeResult<()> {
        entry.previous = self
            .lines()?
            .last()
            .map(|line| Self::line_digest(line))
            .unwrap_or_default();
        let mut line = serde_json::to_string(&entry).map_err(storage)?;
        line.push('\n');
        std::fs::create_dir_all(&self.root).map_err(storage)?;
        let mut file = private_options()
            .create(true)
            .append(true)
            .open(self.history_path())
            .map_err(storage)?;
        let length = file.metadata().map_err(storage)?.len();
        file.write_all(line.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|error| {
                // Half a line would make the whole history unreadable.
                let _ = file.set_len(length);
                storage(error)
            })
    }

    /// Every event, oldest first, after checking the chain.
    pub fn history(&self) -> ChangeResult<Vec<HistoryEntry>> {
        let mut previous = String::new();
        let mut entries = Vec::new();
        for (n, line) in self.lines()?.iter().enumerate() {
            let entry: Option<HistoryEntry> = serde_json::from_str(line).ok();
            match entry {
                Some(entry) if entry.previous == previous => entries.push(entry),
                _ => {
                    let number = (n + 1).to_string();
                    return Err(refuse(
                        "services.data_change.errors.history_damaged",
                        format!(
                            "The change history was edited or damaged at line {number}: {}",
                            self.history_path().display()
                        ),
                    )
                    .with_arg("line", number)
                    .with_arg("path", self.history_path().display().to_string()));
                }
            }
            previous = Self::line_digest(line);
        }
        Ok(entries)
    }

    /// One record per run, newest first.
    pub fn runs(&self) -> ChangeResult<Vec<RunRecord>> {
        let mut runs: Vec<RunRecord> = Vec::new();
        for entry in self.history()? {
            if entry.event == HistoryEvent::Committed
                && let Some(undone) = entry.undoes
                && let Some(run) = runs.iter_mut().find(|r| r.last.run == undone)
            {
                run.undone_by = Some(entry.run);
            }
            match runs.iter_mut().find(|r| r.last.run == entry.run) {
                Some(run) => run.last = entry,
                None => runs.push(RunRecord {
                    last: entry,
                    undone_by: None,
                }),
            }
        }
        runs.reverse();
        Ok(runs)
    }

    /// Refuses a request that already ran here, or might have.
    pub(super) fn check_not_run(&self, request: &ChangeRequest) -> ChangeResult<()> {
        for run in self.runs()? {
            if run.last.request != request.body.id {
                continue;
            }
            match run.last.event {
                HistoryEvent::RolledBack => {}
                HistoryEvent::Committed => {
                    return Err(super::request::already_run());
                }
                HistoryEvent::Started | HistoryEvent::Unknown
                    if run.last.contradicted || run.last.ended.is_some() =>
                {
                    return Err(refuse(
                        "services.data_change.errors.outcome_contradicted",
                        "The database's answer and the rows do not settle how an earlier run of this request ended. If Check Outcome cannot settle it either, look at the rows yourself and make a new request, because this one cannot run again",
                    ));
                }
                HistoryEvent::Started | HistoryEvent::Unknown => {
                    return Err(refuse(
                        "services.data_change.errors.outcome_open",
                        "An earlier run of this request ended without a clear answer from the database. Check its outcome in the history first",
                    ));
                }
            }
        }
        if let Change::Restore { run, .. } = &request.body.change
            && self
                .runs()?
                .iter()
                .any(|r| r.last.run == *run && r.undone_by.is_some())
        {
            return Err(refuse(
                "services.data_change.errors.already_undone",
                "That change was already undone",
            ));
        }
        Ok(())
    }

    fn images_path(&self, run: Uuid) -> PathBuf {
        self.root.join("rows").join(format!("{}.bin", run.simple()))
    }

    /// Proves the credential store works, before a transaction is opened.
    pub(super) fn check_key(&self) -> ChangeResult<()> {
        records_key(self.secrets.as_ref()).map(|_| ())
    }

    pub(super) fn save_images(&self, images: &RunImages) -> ChangeResult<()> {
        let key = records_key(self.secrets.as_ref())?;
        let nonce: [u8; NONCE] = rand::random();
        let plain = serde_json::to_vec(images).map_err(storage)?;
        let sealed = XChaCha20Poly1305::new((&key).into())
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &plain,
                    aad: images.run.as_bytes(),
                },
            )
            .map_err(|_| storage("encryption failed"))?;
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&nonce);
        file.extend_from_slice(&sealed);
        write_private(&self.images_path(images.run), &file)
    }

    pub fn images(&self, run: Uuid) -> ChangeResult<RunImages> {
        let missing = || {
            refuse(
                "services.data_change.errors.no_images",
                "The previous values of this run are not on this computer, or can no longer be read",
            )
        };
        let bytes = std::fs::read(self.images_path(run)).map_err(|_| missing())?;
        let body = bytes.strip_prefix(MAGIC.as_slice()).ok_or_else(missing)?;
        let (nonce, sealed) = body.split_at_checked(NONCE).ok_or_else(missing)?;
        let nonce: [u8; NONCE] = nonce.try_into().map_err(|_| missing())?;
        let key = records_key(self.secrets.as_ref())?;
        let plain = XChaCha20Poly1305::new((&key).into())
            .decrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: sealed,
                    aad: run.as_bytes(),
                },
            )
            .map_err(|_| missing())?;
        serde_json::from_slice(&plain).map_err(storage)
    }

    /// Forgets a run's previous values; the history line stays.
    pub fn delete_images(&self, run: Uuid) -> ChangeResult<()> {
        match std::fs::remove_file(self.images_path(run)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(storage(error)),
            _ => Ok(()),
        }
    }

    pub fn has_images(&self, run: Uuid) -> bool {
        self.images_path(run).is_file()
    }
}

impl RunImages {
    /// An undo file a person chose to keep. It is not encrypted.
    pub fn write_plain(&self, path: &Path) -> ChangeResult<()> {
        write_private(path, &serde_json::to_vec_pretty(self).map_err(storage)?)
    }

    pub fn read_plain(path: &Path) -> ChangeResult<Self> {
        serde_json::from_slice(&std::fs::read(path).map_err(storage)?).map_err(storage)
    }
}

pub(super) fn entry(
    request: &ChangeRequest,
    run: Uuid,
    ran_by: &str,
    approver: Option<String>,
) -> HistoryEntry {
    let body = &request.body;
    let (statement, undoes) = match &body.change {
        Change::Statement { sql } => (sql.clone(), None),
        Change::Restore { run, .. } => (String::new(), Some(*run)),
    };
    HistoryEntry {
        at: now(),
        event: HistoryEvent::Started,
        run,
        request: body.id,
        author: body.author.clone(),
        author_key: request.signed.key.clone(),
        approver,
        ran_by: ran_by.to_string(),
        reason: body.reason.clone(),
        ticket: body.ticket.clone(),
        target: body.target.clone(),
        statement,
        undoes,
        kind: body.effect.kind,
        rows: body.effect.row_count,
        detail: String::new(),
        ended: None,
        contradicted: false,
        warnings: super::run::lasting(&body.effect.warnings),
        previous: String::new(),
    }
}
