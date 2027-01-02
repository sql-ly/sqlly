//! Storage: one JSON object per line in `trail-000001.jsonl` and on, plus
//! `head.json`.
//!
//! **Chain.** Every line ends in `"prev":"…","hash":"…"}`. `hash` is the
//! SHA-256 of the line's bytes before `,"hash"`, and `prev` is the hash of
//! the line before, across files. This is the format of the Embedded audit
//! log, with a head file added: a chain by itself cannot show that its last
//! lines are gone, so `head.json` keeps the number and hash of the newest.
//!
//! **Several processes.** The app, the command line and the MCP server write
//! the same log. Each append holds an exclusive lock on `trail.lock` and
//! starts from the head on disk, never from memory.
//!
//! **Crashes.** The line is written and synced first, then the head. A crash
//! in between leaves lines after the head that continue the chain; the next
//! append takes them over. The very first append writes a head for an empty
//! log before its line, so a log with lines and no head has lost it. A crash
//! inside the line leaves bytes without a
//! line end, which nobody was told had been recorded; the next append removes
//! them and says so in its own entry. Anything else that does not match the
//! head stays where it is and the chain goes on from the head, so
//! verification keeps showing the damage.
//!
//! SQLly never deletes from the log.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{AuditEntry, AuditError};
use crate::lance_util::sha256_hex;
use crate::notebook_security::messages::private_fs;

/// `prev` of the first entry.
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const FORMAT_VERSION: u32 = 1;
const LOCK_FILE: &str = "trail.lock";
const HEAD_FILE: &str = "head.json";
/// A file that has reached this size is not written again.
const SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// What the writer found and repaired before it wrote this entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Recovered {
    /// Bytes of an unfinished line, removed.
    TornWrite { bytes: u64 },
    /// `head.json` was missing or unreadable, so entries cut off before this
    /// one cannot be ruled out.
    HeadMissing,
}

/// An entry as stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SealedEntry {
    pub v: u32,
    pub seq: u64,
    #[serde(flatten)]
    pub entry: AuditEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered: Option<Recovered>,
    pub prev: String,
    /// Not part of what is hashed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hash: String,
}

/// The newest entry, and where the log ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
    pub v: u32,
    pub seq: u64,
    pub hash: String,
    pub(super) segment: u32,
    pub(super) len: u64,
}

impl Head {
    fn start() -> Self {
        Self {
            v: FORMAT_VERSION,
            seq: 0,
            hash: GENESIS.to_string(),
            segment: 1,
            len: 0,
        }
    }
}

/// The chain fields of a line. Read on their own, so a line from a newer
/// version with an action this one does not know can still be checked.
#[derive(Deserialize)]
pub(super) struct Link {
    pub seq: u64,
    pub prev: String,
    pub hash: String,
    #[serde(default)]
    pub recovered: Option<Recovered>,
}

/// The chain fields of `line` and the hash its bytes should carry. `None`
/// when it is not a line this log writes.
pub(super) fn unseal(line: &[u8]) -> Option<(Link, String)> {
    let link: Link = serde_json::from_slice(line).ok()?;
    let suffix = format!(",\"hash\":\"{}\"}}", link.hash);
    let body = line.strip_suffix(suffix.as_bytes())?;
    Some((link, sha256_hex(body)))
}

/// `entry` as one line with its hash.
fn seal(entry: &SealedEntry) -> serde_json::Result<(String, String)> {
    let mut line = serde_json::to_string(entry)?;
    // The object ends in `"prev":"…"}`: hash everything before the brace.
    line.pop();
    let hash = sha256_hex(line.as_bytes());
    line.push_str(",\"hash\":\"");
    line.push_str(&hash);
    line.push_str("\"}\n");
    Ok((line, hash))
}

/// A log folder. Holds no state: everything is read from disk under the lock.
#[derive(Clone, Debug)]
pub struct Trail {
    dir: PathBuf,
    segment_bytes: u64,
}

/// What the log held at one moment, for a reader that then works unlocked.
#[derive(Debug)]
pub(super) struct Snapshot {
    pub head: Option<Head>,
    /// Files in order with the length they had.
    pub files: Vec<(u32, PathBuf, u64)>,
}

impl Trail {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            segment_bytes: SEGMENT_BYTES,
        }
    }

    pub fn default_location() -> Self {
        Self::new(super::trail_dir())
    }

    #[cfg(test)]
    pub(super) fn with_segment_bytes(mut self, bytes: u64) -> Self {
        self.segment_bytes = bytes;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn segment_path(&self, segment: u32) -> PathBuf {
        self.dir.join(format!("trail-{segment:06}.jsonl"))
    }

    pub(super) fn head_path(&self) -> PathBuf {
        self.dir.join(HEAD_FILE)
    }

    /// Append `entry`. `Ok` means the line is on disk.
    pub fn append(&self, entry: AuditEntry) -> Result<Head, AuditError> {
        private_fs::create_private_dir(&self.dir).map_err(|e| AuditError::io(&self.dir, &e))?;
        let _lock = self.lock()?;
        self.append_locked(entry.bounded())
    }

    fn append_locked(&self, entry: AuditEntry) -> Result<Head, AuditError> {
        let (mut head, mut recovered) = match self.read_head()? {
            Some(head) => (head, None),
            None => self.find_head()?,
        };
        if head.len >= self.segment_bytes {
            head.segment += 1;
            head.len = 0;
        }
        let path = self.segment_path(head.segment);
        let fail = |e: std::io::Error| AuditError::io(&path, &e);

        let mut end = file_len(&path).map_err(fail)?;
        if end > head.len {
            let rest = read_from(&path, head.len).map_err(fail)?;
            let taken = adopt(&mut head, &rest);
            let left = &rest[taken..];
            if !left.is_empty() && !left.contains(&b'\n') {
                shorten(&path, head.len).map_err(fail)?;
                end = head.len;
                recovered = recovered.or(Some(Recovered::TornWrite {
                    bytes: left.len() as u64,
                }));
            }
        }

        let (line, hash) = seal(&SealedEntry {
            v: FORMAT_VERSION,
            seq: head.seq + 1,
            entry,
            recovered,
            prev: head.hash.clone(),
            hash: String::new(),
        })
        .map_err(|e| fail(e.into()))?;

        let mut bytes = Vec::with_capacity(line.len() + 1);
        // Only after someone else changed the file: keep their last line and
        // ours apart.
        if end > 0 && !ends_in_newline(&path).map_err(fail)? {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(line.as_bytes());
        let written = open_append(&path).and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_data()
        });
        if let Err(error) = written {
            // The caller is told nothing was recorded, so take it back.
            let _ = shorten(&path, end);
            return Err(fail(error));
        }

        head.v = FORMAT_VERSION;
        head.seq += 1;
        head.hash = hash;
        head.len = end + bytes.len() as u64;
        // The entry is safe already. Without this the head is one behind,
        // which the next append puts right.
        if let Err(error) = self.write_head(&head) {
            tracing::warn!(%error, "the audit log's head file could not be written");
        }
        Ok(head)
    }

    fn write_head(&self, head: &Head) -> std::io::Result<()> {
        private_fs::write_atomic(&self.head_path(), &serde_json::to_vec(head)?)
    }

    /// The stored head; `None` when the file is missing or unreadable.
    pub fn read_head(&self) -> Result<Option<Head>, AuditError> {
        let path = self.head_path();
        match std::fs::read(&path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AuditError::io(&path, &e)),
        }
    }

    /// Where to go on without a head file: after the newest good line.
    fn find_head(&self) -> Result<(Head, Option<Recovered>), AuditError> {
        let segments = self.segments()?;
        let Some((segment, path)) = segments.last() else {
            let head = Head::start();
            self.write_head(&head)
                .map_err(|e| AuditError::io(&self.head_path(), &e))?;
            return Ok((head, None));
        };
        let bytes = read_from(path, 0).map_err(|e| AuditError::io(path, &e))?;
        let mut head = Head::start();
        head.segment = *segment;
        let mut at = 0;
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            at += line.len();
            let Some(body) = line.strip_suffix(b"\n") else {
                break;
            };
            if let Some((link, hash)) = unseal(body)
                && link.hash == hash
            {
                head.seq = link.seq;
                head.hash = hash;
                head.len = at as u64;
            }
        }
        Ok((head, Some(Recovered::HeadMissing)))
    }

    /// How much disk space the entries take. The log only ever grows.
    pub fn size_bytes(&self) -> Result<u64, AuditError> {
        self.segments()?.iter().try_fold(0_u64, |sum, (_, path)| {
            let len = file_len(path).map_err(|e| AuditError::io(path, &e))?;
            Ok(sum.saturating_add(len))
        })
    }

    /// The log's files, oldest first.
    fn segments(&self) -> Result<Vec<(u32, PathBuf)>, AuditError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(AuditError::io(&self.dir, &e)),
        };
        let mut found = Vec::new();
        for entry in entries {
            let path = entry.map_err(|e| AuditError::io(&self.dir, &e))?.path();
            let segment = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("trail-")?.strip_suffix(".jsonl"))
                .and_then(|number| number.parse::<u32>().ok());
            if let Some(segment) = segment {
                found.push((segment, path));
            }
        }
        found.sort();
        Ok(found)
    }

    /// The head and the files at one moment between two appends. A copy in a
    /// folder that cannot be locked is read as it is: nobody writes there.
    pub(super) fn snapshot(&self) -> Result<Snapshot, AuditError> {
        let _lock = if self.dir.is_dir() {
            match self.lock() {
                Ok(lock) => Some(lock),
                Err(AuditError::Busy) => return Err(AuditError::Busy),
                Err(AuditError::Io { .. }) => None,
            }
        } else {
            None
        };
        let head = self.read_head()?;
        let mut files = Vec::new();
        for (segment, path) in self.segments()? {
            let len = file_len(&path).map_err(|e| AuditError::io(&path, &e))?;
            files.push((segment, path, len));
        }
        Ok(Snapshot { head, files })
    }

    fn lock(&self) -> Result<File, AuditError> {
        let path = self.dir.join(LOCK_FILE);
        let file = private_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| AuditError::io(&path, &e))?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => return Err(AuditError::Busy),
                Err(TryLockError::Error(e)) => return Err(AuditError::io(&path, &e)),
            }
        }
    }
}

/// Move `head` over the lines of `rest` that continue its chain. Returns the
/// bytes taken.
fn adopt(head: &mut Head, rest: &[u8]) -> usize {
    let mut taken = 0;
    for line in rest.split_inclusive(|b| *b == b'\n') {
        let Some((link, hash)) = line.strip_suffix(b"\n").and_then(unseal) else {
            break;
        };
        if link.hash != hash || link.seq != head.seq + 1 || link.prev != head.hash {
            break;
        }
        head.seq = link.seq;
        head.hash = hash;
        head.len += line.len() as u64;
        taken += line.len();
    }
    taken
}

/// Call `each` with every complete line in the first `len` bytes, without its
/// line end. Returns the bytes of an unfinished last line.
pub(super) fn for_each_line(
    path: &Path,
    len: u64,
    mut each: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<u64> {
    let mut reader = BufReader::new(File::open(path)?.take(len));
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(0);
        }
        if line.pop_if(|b| *b == b'\n').is_none() {
            return Ok(line.len() as u64);
        }
        each(&line)?;
    }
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

fn open_append(path: &Path) -> std::io::Result<File> {
    private_options().append(true).create(true).open(path)
}

fn file_len(path: &Path) -> std::io::Result<u64> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

pub(super) fn read_from(path: &Path, start: u64) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn ends_in_newline(path: &Path) -> std::io::Result<bool> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}

/// Through its own handle: Windows does not let an append handle shorten.
fn shorten(path: &Path, len: u64) -> std::io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_len(len)?;
    file.sync_data()
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
