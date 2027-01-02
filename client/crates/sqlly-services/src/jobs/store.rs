//! What jobs leave on this computer: state, run history, locks and the list
//! of installed schedules. None of it holds a value from a result or a
//! secret.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::alerts::AlertState;
use super::condition::{Seen, hex};
use super::install::{Backend, Names};
use super::render::Command;

/// Runs kept for each job.
pub const HISTORY: usize = 500;

pub const NAMES: Names = Names {
    label: "app.sqlly.job",
    unit: "sqlly-job",
    task: "SQLLY\\Job",
};

pub fn run_command(program: &str, file: &Path, name: &str) -> Command {
    Command {
        program: program.to_string(),
        args: vec![
            "jobs".into(),
            "run".into(),
            name.to_string(),
            "--file".into(),
            file.display().to_string(),
            "--scheduled".into(),
        ],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The work finished; the job has no condition.
    Done,
    ConditionTrue,
    ConditionFalse,
    /// The first run of `changed`.
    Baseline,
    /// The data could not be read or judged.
    Unknown,
    Failed,
    Refused,
    Cancelled,
    /// The computer or the process stopped in the middle.
    Interrupted,
    SkippedOverlap,
    SkippedMissed,
    SkippedPaused,
}

impl Outcome {
    /// Counts towards pausing the job.
    pub fn is_failure(self) -> bool {
        matches!(
            self,
            Outcome::Unknown | Outcome::Failed | Outcome::Refused | Outcome::Interrupted
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Manual,
    Scheduled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    pub channel: String,
    /// `sent`, `not_sent`, `refused`, `no_secret` or `unknown`.
    pub result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One line of the history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub job: String,
    pub trigger: Trigger,
    pub started: DateTime<Utc>,
    pub finished: DateTime<Utc>,
    pub outcome: Outcome,
    /// Why, in words. Names columns and limits, never values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<PathBuf>,
    #[serde(default)]
    pub attempts: u32,
    /// Scheduled times this run stands in for, beside its own.
    #[serde(default)]
    pub missed: u32,
    /// The run before this one stopped before it finished.
    #[serde(default)]
    pub after_interruption: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deliveries: Vec<Sent>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelState {
    pub alerts: AlertState,
    /// A message sent then may or may not have arrived.
    pub unsure_since: Option<DateTime<Utc>>,
    /// What started and could not be told, by its key. It may have ended
    /// before the next message gets through.
    pub unsent: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub consecutive_failures: u32,
    pub paused: bool,
    /// Scheduled times up to here have been handled.
    pub evaluated_until: Option<DateTime<Utc>>,
    /// Set while a run is under way.
    pub running_since: Option<DateTime<Utc>>,
    pub seen: Option<Seen>,
    pub channels: std::collections::BTreeMap<String, ChannelState>,
}

/// A job handed to this computer's scheduler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    /// The name of its scheduler entry. Kept, because it cannot be worked
    /// out again once the file is moved or gone.
    #[serde(default)]
    pub id: String,
    pub file: PathBuf,
    pub job: String,
    pub cron: String,
    #[serde(default)]
    pub tz: Option<String>,
    pub backend: Backend,
    pub at: DateTime<Utc>,
    /// The job this computer's user accepted (`consent::approval`).
    #[serde(default)]
    pub approved: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Registry {
    #[serde(default)]
    schedules: Vec<Installed>,
    /// Jobs files the app shows beside its own.
    #[serde(default)]
    files: Vec<PathBuf>,
}

pub struct Store {
    root: PathBuf,
}

/// Held while a job runs. The system lets go of it when the process ends,
/// also after a crash.
pub struct Lock(#[allow(dead_code)] File);

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let folder = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(folder).map_err(text)?;
    // Created readable by its owner only.
    let mut file = tempfile::NamedTempFile::new_in(folder).map_err(text)?;
    file.write_all(bytes).map_err(text)?;
    file.as_file().sync_all().map_err(text)?;
    file.persist(path).map_err(text)?;
    Ok(())
}

/// One job of one file, as a name for files and scheduler entries.
pub fn job_id(file: &Path, name: &str) -> String {
    let path = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let mut hash = Sha256::new();
    hash.update(path.to_string_lossy().as_bytes());
    hash.update([0]);
    hash.update(name.as_bytes());
    let readable: String = name.chars().take(32).collect();
    format!("{readable}-{}", &hex(&hash.finalize())[..10])
}

impl Store {
    /// `SQLLY_JOBS_DATA_DIR`, else `<data dir>/SQLLY/jobs`.
    pub fn open() -> Result<Self, String> {
        if let Some(root) = std::env::var_os("SQLLY_JOBS_DATA_DIR").filter(|v| !v.is_empty()) {
            return Ok(Self::at(root));
        }
        dirs::data_dir()
            .map(|data| Self::at(data.join("SQLLY").join("jobs")))
            .ok_or_else(|| "this account has no data folder; set SQLLY_JOBS_DATA_DIR".into())
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The jobs file used when none is named and the folder has none.
    pub fn default_file(&self) -> PathBuf {
        self.root.join(super::file::FILE_NAME)
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    fn state_path(&self, id: &str) -> PathBuf {
        self.root.join("state").join(format!("{id}.json"))
    }

    fn history_path(&self, id: &str) -> PathBuf {
        self.root.join("history").join(format!("{id}.jsonl"))
    }

    fn lock_file(&self, name: &str) -> Result<File, String> {
        let folder = self.root.join("locks");
        std::fs::create_dir_all(&folder).map_err(text)?;
        File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(folder.join(format!("{name}.lock")))
            .map_err(text)
    }

    /// `None` when another run of this job has it.
    pub fn lock(&self, id: &str) -> Result<Option<Lock>, String> {
        let file = self.lock_file(id)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Lock(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(text(e)),
        }
    }

    /// An unreadable state is an error: starting fresh could send an alert
    /// twice or run a missed change again.
    pub fn state(&self, id: &str) -> Result<State, String> {
        let path = self.state_path(id);
        match std::fs::read_to_string(&path) {
            Ok(json) => serde_json::from_str(&json)
                .map_err(|e| format!("{} is damaged: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    pub fn save_state(&self, id: &str, state: &State) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(state).map_err(text)?;
        write_private(&self.state_path(id), &json)
    }

    /// Leave nothing of a removed job behind but its history: another job of
    /// its name must not start paused, or compare with the old one's rows.
    /// `false` when a run is under way, which saves its state at its end.
    pub fn forget(&self, id: &str) -> Result<bool, String> {
        let Some(_lock) = self.lock(id)? else {
            return Ok(false);
        };
        match std::fs::remove_file(self.state_path(id)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(format!("cannot remove the job's state: {e}")),
        }
    }

    /// Newest last. A line cut off by a crash is left out.
    pub fn history(&self, id: &str) -> Result<Vec<Record>, String> {
        match std::fs::read_to_string(self.history_path(id)) {
            Ok(lines) => Ok(lines
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(format!("cannot read the job's history: {e}")),
        }
    }

    pub fn remember(&self, id: &str, record: &Record) -> Result<(), String> {
        // A run skipped for overlap writes while the other one may finish.
        let writing = self.lock_file(&format!("{id}.history"))?;
        writing.lock().map_err(text)?;
        let path = self.history_path(id);
        let mut records = self.history(id)?;
        if records.len() >= HISTORY {
            records.drain(..=records.len() - HISTORY);
        }
        records.push(record.clone());
        let mut lines = Vec::new();
        for record in &records {
            serde_json::to_writer(&mut lines, record).map_err(text)?;
            lines.push(b'\n');
        }
        write_private(&path, &lines)
    }

    fn registry(&self) -> Result<Registry, String> {
        let path = self.root.join("schedules.json");
        match std::fs::read_to_string(&path) {
            Ok(json) => serde_json::from_str(&json)
                .map_err(|e| format!("{} is damaged: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    fn change_registry(&self, change: impl FnOnce(&mut Registry)) -> Result<(), String> {
        // The app and a terminal may both schedule something.
        let writing = self.lock_file("schedules")?;
        writing.lock().map_err(text)?;
        let mut registry = self.registry()?;
        change(&mut registry);
        let json = serde_json::to_vec_pretty(&registry).map_err(text)?;
        write_private(&self.root.join("schedules.json"), &json)
    }

    pub fn installed(&self) -> Result<Vec<Installed>, String> {
        Ok(self.registry()?.schedules)
    }

    pub fn find_installed(&self, file: &Path, job: &str) -> Result<Option<Installed>, String> {
        let id = job_id(file, job);
        Ok(self
            .installed()?
            .into_iter()
            .find(|entry| job_id(&entry.file, &entry.job) == id))
    }

    pub fn add_installed(&self, entry: Installed) -> Result<(), String> {
        let id = job_id(&entry.file, &entry.job);
        self.change_registry(|registry| {
            registry
                .schedules
                .retain(|old| job_id(&old.file, &old.job) != id);
            registry.schedules.push(entry);
        })
    }

    pub fn remove_installed(&self, file: &Path, job: &str) -> Result<(), String> {
        let id = job_id(file, job);
        self.change_registry(|registry| {
            registry
                .schedules
                .retain(|old| job_id(&old.file, &old.job) != id);
        })
    }

    /// Every jobs file known here: the default one, those added in the app
    /// and those with an installed schedule.
    pub fn files(&self) -> Result<Vec<PathBuf>, String> {
        let registry = self.registry()?;
        let mut files = vec![self.default_file()];
        let others = registry
            .files
            .into_iter()
            .chain(registry.schedules.into_iter().map(|entry| entry.file));
        for file in others {
            if !files.contains(&file) {
                files.push(file);
            }
        }
        Ok(files)
    }

    pub fn add_file(&self, file: &Path) -> Result<(), String> {
        let file = file.to_path_buf();
        self.change_registry(|registry| {
            if !registry.files.contains(&file) {
                registry.files.push(file);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(outcome: Outcome) -> Record {
        let at = "2026-12-27T07:00:00Z".parse().unwrap();
        Record {
            id: "r".into(),
            job: "late".into(),
            trigger: Trigger::Scheduled,
            started: at,
            finished: at,
            outcome,
            detail: None,
            rows: None,
            output: None,
            attempts: 1,
            missed: 0,
            after_interruption: false,
            deliveries: Vec::new(),
        }
    }

    #[test]
    fn two_runs_of_one_job_cannot_hold_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let first = store.lock("a").unwrap();
        assert!(first.is_some());
        assert!(store.lock("a").unwrap().is_none());
        assert!(store.lock("b").unwrap().is_some());
        drop(first);
        assert!(store.lock("a").unwrap().is_some());
    }

    #[test]
    fn the_same_name_in_two_files_is_two_jobs() {
        let one = job_id(Path::new("/a/sqlly-jobs.toml"), "late");
        let two = job_id(Path::new("/b/sqlly-jobs.toml"), "late");
        assert_ne!(one, two);
        assert!(one.starts_with("late-"));
    }

    #[test]
    fn history_is_bounded_and_survives_a_cut_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        for _ in 0..3 {
            store.remember("a", &record(Outcome::Done)).unwrap();
        }
        let path = store.history_path("a");
        let mut lines = std::fs::read_to_string(&path).unwrap();
        lines.push_str("{\"id\": \"cut");
        std::fs::write(&path, lines).unwrap();
        assert_eq!(store.history("a").unwrap().len(), 3);
        for _ in 0..HISTORY {
            store.remember("a", &record(Outcome::Done)).unwrap();
        }
        store.remember("a", &record(Outcome::Failed)).unwrap();
        let kept = store.history("a").unwrap();
        assert_eq!(kept.len(), HISTORY);
        assert_eq!(kept.last().unwrap().outcome, Outcome::Failed);
    }

    #[test]
    fn a_new_job_of_a_removed_ones_name_starts_afresh() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let paused = State {
            paused: true,
            ..State::default()
        };
        store.save_state("a", &paused).unwrap();
        store.remember("a", &record(Outcome::Failed)).unwrap();
        let running = store.lock("a").unwrap();
        assert_eq!(store.forget("a"), Ok(false));
        assert_eq!(store.state("a"), Ok(paused));
        drop(running);
        assert_eq!(store.forget("a"), Ok(true));
        assert_eq!(store.state("a"), Ok(State::default()));
        assert_eq!(store.history("a").unwrap().len(), 1);
        assert_eq!(store.forget("a"), Ok(true), "nothing was left");
    }

    #[test]
    fn a_damaged_state_is_not_taken_for_a_fresh_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        assert_eq!(store.state("a"), Ok(State::default()));
        store.save_state("a", &State::default()).unwrap();
        std::fs::write(store.state_path("a"), "{").unwrap();
        assert!(store.state("a").is_err());
    }
}
