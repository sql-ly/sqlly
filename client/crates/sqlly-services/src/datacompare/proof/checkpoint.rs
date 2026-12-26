//! The resume file: one JSON line per finished range, appended as the run
//! goes, so an interruption loses at most the range it hit.

use std::collections::BTreeMap;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::digest::{DiffCounts, RangeChecksum};
use super::report::{Activity, Example, TableReport, Totals};
use super::sql::KeyRange;

const VERSION: u32 = 4;

/// Which data the file describes. All of it must match to resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub version: u32,
    /// Another version of the program may encode a value differently.
    pub made_by: String,
    pub plan: String,
    /// What each side reads, from [`super::doubt::connection_key`].
    pub source: String,
    pub target: String,
}

impl Header {
    pub fn new(plan: String, source: String, target: String) -> Self {
        Self {
            version: VERSION,
            made_by: env!("CARGO_PKG_VERSION").to_string(),
            plan,
            source,
            target,
        }
    }
}

/// What tells whether a table was written to since.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Mark {
    /// Moves with every write. Absent where the server offers none, or this
    /// login may not see it.
    pub counter: Option<String>,
    /// Which table of which database the counter belongs to; empty where the
    /// counter says so itself. Without it nothing is kept for another run.
    pub place: Option<String>,
    pub writers: Writers,
}

/// Whether someone had written to the table without having ended the
/// transaction when the counter was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Writers {
    None,
    Some,
    #[default]
    Unknown,
}

impl Mark {
    /// Whether the table changed after this mark, given the counter now.
    pub fn activity(&self, now: Option<&str>) -> Activity {
        let (Some(before), Some(now)) = (self.counter.as_deref(), now) else {
            return Activity::Unknown;
        };
        match self.writers {
            _ if before != now => Activity::Changed,
            // Their rows may appear at any moment without moving the counter.
            Writers::Some => Activity::Changed,
            Writers::None => Activity::Quiet,
            Writers::Unknown => Activity::Unknown,
        }
    }

    /// Whether what was read after this mark still holds in another run.
    /// `now` is the counter and the place as they are.
    pub fn still_holds(&self, now: Option<&str>, place: Option<&str>) -> bool {
        self.activity(now) == Activity::Quiet
            && self.place.is_some()
            && self.place.as_deref() == place
    }
}

/// Fixed when a table starts and reused when it is resumed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableStart {
    pub ranges: Vec<KeyRange>,
    /// Digest of the columns compared and left out, with their types.
    pub layout: String,
    pub source_rows: u64,
    pub target_rows: u64,
    pub source_mark: Mark,
    pub target_mark: Mark,
    /// Per column: totals of each side.
    pub totals: Vec<(Option<Totals>, Option<Totals>)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RangeResult {
    pub counts: DiffCounts,
    pub by_checksum: bool,
    /// What each side held, for telling whether a second reading is the same.
    pub source_sum: RangeChecksum,
    pub target_sum: RangeChecksum,
    pub examples: Vec<Example>,
    pub reread: u64,
    pub resolved: u64,
    /// Per column: values a tolerance changed, and examples it appears in.
    pub tolerated: Vec<u64>,
    pub in_examples: Vec<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum Record {
    Run {
        header: Header,
        started_at: String,
    },
    Start {
        table: usize,
        start: TableStart,
    },
    Range {
        table: usize,
        range: usize,
        result: RangeResult,
    },
    Done {
        table: usize,
        report: Box<TableReport>,
    },
}

#[derive(Debug, Default)]
pub struct TableProgress {
    pub start: Option<TableStart>,
    pub ranges: BTreeMap<usize, RangeResult>,
    pub done: Option<TableReport>,
}

/// What an earlier run left behind.
#[derive(Debug, Default)]
pub struct Earlier {
    pub started: Vec<String>,
    pub tables: BTreeMap<usize, TableProgress>,
}

#[derive(Debug)]
pub enum ResumeError {
    Io(std::io::Error),
    /// The file is from another plan, connection or version.
    OtherRun,
    /// There is a finished or unfinished run here and resume was not asked.
    Exists(PathBuf),
}

impl std::fmt::Display for ResumeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ResumeError {}

impl From<std::io::Error> for ResumeError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

pub struct Checkpoint {
    file: Option<std::fs::File>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existing {
    Refuse,
    Resume,
    Replace,
}

impl Checkpoint {
    /// A run that cannot be resumed.
    pub fn none() -> Self {
        Self { file: None }
    }

    pub fn open(
        path: &Path,
        header: &Header,
        started_at: &str,
        existing: Existing,
    ) -> Result<(Self, Earlier), ResumeError> {
        let mut earlier = Earlier::default();
        if path.exists() {
            match existing {
                Existing::Refuse => return Err(ResumeError::Exists(path.to_path_buf())),
                Existing::Resume => earlier = read(path, header)?,
                // Only a file this code wrote is ever replaced.
                Existing::Replace => {
                    if !is_ours(path)? {
                        return Err(ResumeError::OtherRun);
                    }
                }
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true);
        if earlier.started.is_empty() {
            options.write(true).truncate(true);
        } else {
            options.append(true);
        }
        #[cfg(unix)]
        {
            // Examples hold data; keep them to the person running the check.
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        if !earlier.started.is_empty() {
            // End a line the interruption may have cut.
            file.write_all(b"\n")?;
        }
        let mut checkpoint = Self { file: Some(file) };
        checkpoint.write(&Record::Run {
            header: header.clone(),
            started_at: started_at.to_string(),
        })?;
        Ok((checkpoint, earlier))
    }

    fn write(&mut self, record: &Record) -> std::io::Result<()> {
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        file.write_all(&line)
    }

    pub fn start(&mut self, table: usize, start: &TableStart) -> std::io::Result<()> {
        self.write(&Record::Start {
            table,
            start: start.clone(),
        })
    }

    pub fn range(
        &mut self,
        table: usize,
        range: usize,
        result: &RangeResult,
    ) -> std::io::Result<()> {
        self.write(&Record::Range {
            table,
            range,
            result: result.clone(),
        })
    }

    pub fn done(&mut self, table: usize, report: &TableReport) -> std::io::Result<()> {
        self.write(&Record::Done {
            table,
            report: Box::new(report.clone()),
        })
    }
}

fn is_ours(path: &Path) -> std::io::Result<bool> {
    let mut first = String::new();
    std::io::BufReader::new(std::fs::File::open(path)?).read_line(&mut first)?;
    Ok(first.is_empty() || matches!(serde_json::from_str(&first), Ok(Record::Run { .. })))
}

fn read(path: &Path, header: &Header) -> Result<Earlier, ResumeError> {
    let mut earlier = Earlier::default();
    for line in std::io::BufReader::new(std::fs::File::open(path)?).lines() {
        let line = line?;
        // A cut line is the record the interruption hit: that work is redone.
        let Ok(record) = serde_json::from_str::<Record>(&line) else {
            continue;
        };
        match record {
            Record::Run {
                header: found,
                started_at,
            } => {
                if found != *header {
                    return Err(ResumeError::OtherRun);
                }
                earlier.started.push(started_at);
            }
            _ if earlier.started.is_empty() => return Err(ResumeError::OtherRun),
            Record::Start { table, start } => {
                // A new start means the earlier ranges no longer apply.
                earlier.tables.insert(
                    table,
                    TableProgress {
                        start: Some(start),
                        ..TableProgress::default()
                    },
                );
            }
            Record::Range {
                table,
                range,
                result,
            } => {
                earlier
                    .tables
                    .entry(table)
                    .or_default()
                    .ranges
                    .insert(range, result);
            }
            Record::Done { table, report } => {
                earlier.tables.entry(table).or_default().done = Some(*report);
            }
        }
    }
    if earlier.started.is_empty() {
        return Err(ResumeError::OtherRun);
    }
    Ok(earlier)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(plan: &str) -> Header {
        Header::new(plan.into(), "a".into(), "b".into())
    }

    fn start() -> TableStart {
        TableStart {
            ranges: vec![KeyRange {
                from: Some(-5),
                to: Some(i128::from(u64::MAX) + 1),
            }],
            layout: String::new(),
            source_rows: 1,
            target_rows: 1,
            source_mark: Mark::default(),
            target_mark: Mark::default(),
            totals: vec![],
        }
    }

    #[test]
    fn only_a_counter_that_covers_everyone_says_quiet() {
        let mark = |writers, place: Option<&str>| Mark {
            counter: Some("7".into()),
            place: place.map(Into::into),
            writers,
        };
        use Activity::{Changed, Quiet, Unknown};
        for (writers, same, moved) in [
            (Writers::None, Quiet, Changed),
            (Writers::Some, Changed, Changed),
            (Writers::Unknown, Unknown, Changed),
        ] {
            let mark = mark(writers, Some("t"));
            assert_eq!(mark.activity(Some("7")), same, "{writers:?}");
            assert_eq!(mark.activity(Some("8")), moved, "{writers:?}");
            assert_eq!(mark.activity(None), Unknown, "{writers:?}");
            assert_eq!(
                mark.still_holds(Some("7"), Some("t")),
                writers == Writers::None
            );
            assert!(!mark.still_holds(Some("7"), Some("u")));
            assert!(!mark.still_holds(Some("7"), None));
        }
        // The counter alone is enough to watch one run, not to resume it.
        assert_eq!(mark(Writers::None, None).activity(Some("7")), Quiet);
        assert!(!mark(Writers::None, None).still_holds(Some("7"), None));
        assert_eq!(Mark::default().activity(Some("7")), Unknown);
    }

    #[test]
    fn an_interrupted_line_loses_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.jsonl");
        let h = header("p");
        let (mut c, _) = Checkpoint::open(&path, &h, "t1", Existing::Refuse).unwrap();
        c.start(0, &start()).unwrap();
        c.range(0, 0, &RangeResult::default()).unwrap();
        c.range(0, 1, &RangeResult::default()).unwrap();
        drop(c);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, &text[..text.len() - 20]).unwrap();

        let (mut c, earlier) = Checkpoint::open(&path, &h, "t2", Existing::Resume).unwrap();
        assert_eq!(earlier.tables[&0].ranges.len(), 1);
        assert_eq!(earlier.tables[&0].start, Some(start()));
        c.range(0, 1, &RangeResult::default()).unwrap();
        drop(c);
        let (_, earlier) = Checkpoint::open(&path, &h, "t3", Existing::Resume).unwrap();
        assert_eq!(earlier.started, ["t1", "t2"]);
        assert_eq!(earlier.tables[&0].ranges.len(), 2);
    }

    #[test]
    fn another_plan_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.jsonl");
        drop(Checkpoint::open(&path, &header("p"), "t", Existing::Refuse).unwrap());
        assert!(matches!(
            Checkpoint::open(&path, &header("q"), "t", Existing::Resume),
            Err(ResumeError::OtherRun)
        ));
        assert!(matches!(
            Checkpoint::open(&path, &header("p"), "t", Existing::Refuse),
            Err(ResumeError::Exists(_))
        ));
    }

    #[test]
    fn a_file_of_something_else_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "my notes\n").unwrap();
        assert!(Checkpoint::open(&path, &header("p"), "t", Existing::Replace).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "my notes\n");
    }
}
