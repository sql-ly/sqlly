//! Check a log against its own chain, its head file, and optionally a head
//! noted down somewhere else.

use super::store::{GENESIS, Recovered, Trail, for_each_line, unseal};
use super::{AuditEntry, AuditError};

/// Problems listed in full; the rest are counted.
const LISTED: usize = 200;

/// A number and hash noted down earlier: `12:ab34…`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub seq: u64,
    pub hash: String,
}

impl std::str::FromStr for Anchor {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let usage = || format!("{text:?} is not an entry number and its hash, such as 120:9f2c…");
        let (seq, hash) = text.trim().split_once(':').ok_or_else(usage)?;
        let seq: u64 = seq.trim().parse().map_err(|_| usage())?;
        let hash = hash.trim().to_ascii_lowercase();
        if seq == 0 || hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(usage());
        }
        Ok(Self { seq, hash })
    }
}

impl std::fmt::Display for Anchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.seq, self.hash)
    }
}

/// Where a line is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub file: String,
    pub line: u64,
}

impl std::fmt::Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} line {}", self.file, self.line)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Problem {
    #[error("{at}: this line is not an audit entry")]
    NotAnEntry { at: Place },
    #[error("{at}: entry {seq} was changed after it was written")]
    Changed { at: Place, seq: u64 },
    #[error("{at}: entry {seq} follows entry {after}; the entries between them were removed")]
    Removed { at: Place, after: u64, seq: u64 },
    #[error("{at}: entry {seq} stands after entry {after}; entries were moved or repeated")]
    Moved { at: Place, after: u64, seq: u64 },
    #[error("{at}: entry {seq} does not carry the hash of the entry before it")]
    Unlinked { at: Place, seq: u64 },
    #[error("the log ends at entry {last}, but entry {head} was written; the end was cut off")]
    CutOff { last: u64, head: u64 },
    #[error("entry {seq} is not the one the head file recorded")]
    HeadDiffers { seq: u64 },
    #[error("the head file is missing or unreadable, so a cut-off end cannot be ruled out")]
    HeadMissing,
    #[error(
        "{at}: entry {seq} was written while the head file was missing; entries before it may have been cut off"
    )]
    HeadWasMissing { at: Place, seq: u64 },
    #[error("entry {seq}, which you noted down, is not in the log")]
    AnchorMissing { seq: u64 },
    #[error("entry {seq} does not have the hash you noted down; the log was rewritten")]
    AnchorDiffers { seq: u64 },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verification {
    pub files: usize,
    pub entries: u64,
    /// The newest entry of the log as it stands.
    pub last: Option<Anchor>,
    pub problems: Vec<Problem>,
    /// Problems beyond the ones listed.
    pub more_problems: u64,
    /// Unfinished lines a crash left, in the log now or removed since. Not
    /// a problem: no such entry was ever reported as written.
    pub crashed_writes: u64,
    /// Entries this version cannot show, with their chain intact.
    pub unknown_entries: u64,
    /// Whether an outside head was given and matched.
    pub anchored: bool,
}

impl Verification {
    pub fn is_intact(&self) -> bool {
        self.problems.is_empty()
    }

    fn found(&mut self, problem: Problem) {
        if self.problems.len() < LISTED {
            self.problems.push(problem);
        } else {
            self.more_problems += 1;
        }
    }
}

/// Read the whole log and check every entry. Writers are held up only while
/// the head and the file sizes are read. An empty folder is an intact log
/// with no entries.
pub fn verify(trail: &Trail, anchor: Option<&Anchor>) -> Result<Verification, AuditError> {
    let snapshot = trail.snapshot()?;
    let mut result = Verification {
        files: snapshot.files.len(),
        ..Verification::default()
    };
    // The entry the next line has to follow; `None` after a line that is no
    // entry, where nothing is known.
    let mut before = Some((0_u64, GENESIS.to_string()));
    let mut highest = 0;
    let mut head_hash_seen = None;
    let mut anchor_seen = None;

    for (_, path, len) in &snapshot.files {
        let file = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut line_number = 0;
        let torn = for_each_line(path, *len, |line| {
            line_number += 1;
            let at = Place {
                file: file.clone(),
                line: line_number,
            };
            let Some((link, hash)) = unseal(line) else {
                result.found(Problem::NotAnEntry { at });
                before = None;
                return Ok(());
            };
            result.entries += 1;
            let seq = link.seq;
            if link.hash != hash {
                result.found(Problem::Changed {
                    at: at.clone(),
                    seq,
                });
            } else if serde_json::from_slice::<AuditEntry>(line).is_err() {
                result.unknown_entries += 1;
            }
            if let Some((after, prev)) = before.take() {
                if seq > after + 1 {
                    result.found(Problem::Removed {
                        at: at.clone(),
                        after,
                        seq,
                    });
                } else if seq <= after {
                    result.found(Problem::Moved {
                        at: at.clone(),
                        after,
                        seq,
                    });
                } else if link.prev != prev {
                    result.found(Problem::Unlinked {
                        at: at.clone(),
                        seq,
                    });
                }
            }
            match link.recovered {
                Some(Recovered::HeadMissing) => {
                    result.found(Problem::HeadWasMissing { at, seq });
                }
                Some(Recovered::TornWrite { .. }) => result.crashed_writes += 1,
                None => {}
            }
            if snapshot.head.as_ref().is_some_and(|h| h.seq == seq) {
                head_hash_seen = Some(link.hash.clone());
            }
            if anchor.is_some_and(|a| a.seq == seq) {
                anchor_seen = Some(link.hash.clone());
            }
            highest = highest.max(seq);
            result.last = Some(Anchor {
                seq,
                hash: link.hash.clone(),
            });
            before = Some((seq, link.hash));
            Ok(())
        })
        .map_err(|e| AuditError::io(path, &e))?;
        result.crashed_writes += u64::from(torn > 0);
    }

    match &snapshot.head {
        Some(head) => match head_hash_seen {
            Some(hash) if hash != head.hash => {
                result.found(Problem::HeadDiffers { seq: head.seq });
            }
            Some(_) => {}
            None if head.seq > highest => result.found(Problem::CutOff {
                last: highest,
                head: head.seq,
            }),
            // Somewhere in the middle: already reported as removed.
            None => {}
        },
        // The head is written before the first line ever is.
        None if !snapshot.files.is_empty() => result.found(Problem::HeadMissing),
        None => {}
    }
    if let Some(anchor) = anchor {
        match anchor_seen {
            Some(hash) if hash == anchor.hash => result.anchored = true,
            Some(_) => result.found(Problem::AnchorDiffers { seq: anchor.seq }),
            None => result.found(Problem::AnchorMissing { seq: anchor.seq }),
        }
    }
    Ok(result)
}
