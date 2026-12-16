#[cfg(not(target_arch = "wasm32"))]
use std::collections::BTreeSet;
use std::sync::Mutex;

use sqlly_retrieval::{QueryId, RetrievalError, RunId, SearchRun};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RunStoreError {
    #[error("run ID `{run_id}` is already stored")]
    DuplicateRunId { run_id: RunId },
    #[error("invalid search run: {0}")]
    InvalidRun(#[from] RetrievalError),
    #[error("could not serialize search run: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("invalid search run at JSONL line {line}: {detail}")]
    InvalidRecord { line: usize, detail: String },
    #[cfg(not(target_arch = "wasm32"))]
    #[error("search run store I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, RunStoreError>;

/// Append-only storage for frozen retrieval runs, in insertion order.
pub trait RunStore: Send + Sync {
    fn append(&self, run: &SearchRun) -> Result<()>;

    fn list(&self) -> Result<Vec<SearchRun>>;

    fn get(&self, run_id: &RunId) -> Result<Option<SearchRun>> {
        Ok(self.list()?.into_iter().find(|run| run.run_id() == run_id))
    }

    fn list_for_query(&self, query_id: &QueryId) -> Result<Vec<SearchRun>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|run| run.query_id() == query_id)
            .collect())
    }
}

#[derive(Debug, Default)]
pub struct MemoryRunStore {
    runs: Mutex<Vec<SearchRun>>,
}

impl MemoryRunStore {
    fn runs(&self) -> std::sync::MutexGuard<'_, Vec<SearchRun>> {
        self.runs.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl RunStore for MemoryRunStore {
    fn append(&self, run: &SearchRun) -> Result<()> {
        run.validate()?;
        let mut runs = self.runs();
        reject_duplicate(&runs, run.run_id())?;
        runs.push(run.clone());
        Ok(())
    }

    fn list(&self) -> Result<Vec<SearchRun>> {
        Ok(self.runs().clone())
    }
}

fn reject_duplicate(runs: &[SearchRun], run_id: &RunId) -> Result<()> {
    if runs.iter().any(|run| run.run_id() == run_id) {
        return Err(RunStoreError::DuplicateRunId {
            run_id: run_id.clone(),
        });
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn run_line(run: &SearchRun) -> Result<String> {
    run.validate()?;
    let mut line = serde_json::to_string(run)?;
    line.push('\n');
    Ok(line)
}

#[cfg(not(target_arch = "wasm32"))]
pub const SEARCH_RUNS_FILE_NAME: &str = "search-runs.jsonl";

#[cfg(not(target_arch = "wasm32"))]
const LOCK_FILE_NAME: &str = ".search-runs.lock";

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub struct JsonlRunStore {
    root: std::path::PathBuf,
    /// Run IDs already validated in the file's prefix. Appends parse only the
    /// bytes written since (by this or another instance), so a long history is
    /// not re-read and re-decoded on every append.
    index: Mutex<Option<RunIndex>>,
    /// Bytes decoded by appends since construction (observability for tests).
    append_parsed_bytes: std::sync::atomic::AtomicU64,
}

/// How many bytes before the indexed end are remembered to detect a file that
/// was rewritten rather than appended to (a rewrite forces a full re-parse).
#[cfg(not(target_arch = "wasm32"))]
const INDEX_GUARD_BYTES: usize = 256;

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Default)]
struct RunIndex {
    ids: BTreeSet<RunId>,
    /// Bytes of the file covered by complete, validated records.
    valid_bytes: u64,
    /// Line number the next unparsed record starts on.
    next_line: usize,
    /// The last (up to) [`INDEX_GUARD_BYTES`] bytes of the validated prefix.
    guard: Vec<u8>,
}

#[cfg(not(target_arch = "wasm32"))]
impl RunIndex {
    fn record_appended(&mut self, written: &[u8], run_id: RunId) {
        self.ids.insert(run_id);
        self.valid_bytes += written.len() as u64;
        self.next_line += 1;
        self.guard.extend_from_slice(written);
        let excess = self.guard.len().saturating_sub(INDEX_GUARD_BYTES);
        self.guard.drain(..excess);
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl JsonlRunStore {
    pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            root: root.into(),
            index: Mutex::new(None),
            append_parsed_bytes: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn path(&self) -> std::path::PathBuf {
        self.root.join(SEARCH_RUNS_FILE_NAME)
    }

    fn lock_file(&self) -> Result<std::fs::File> {
        use std::fs::OpenOptions;

        std::fs::create_dir_all(&self.root)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(LOCK_FILE_NAME))?;
        file.lock()?;
        Ok(file)
    }

    fn read(&self) -> Result<ParsedRuns> {
        match std::fs::read(self.path()) {
            Ok(bytes) => parse_runs(&bytes, &BTreeSet::new(), 1),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ParsedRuns::default()),
            Err(error) => Err(error.into()),
        }
    }

    /// Bring `cached` up to date with the file, parsing only bytes past the
    /// indexed prefix when that prefix is unchanged. Must run under both locks.
    /// Returns the file length observed.
    fn refresh_index(&self, cached: &mut Option<RunIndex>) -> Result<u64> {
        use std::io::{Read as _, Seek as _, SeekFrom};

        let mut file = match std::fs::File::open(self.path()) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                *cached = Some(RunIndex {
                    next_line: 1,
                    ..RunIndex::default()
                });
                return Ok(0);
            }
            Err(error) => return Err(error.into()),
        };
        let len = file.metadata()?.len();
        let reusable = match cached.as_ref() {
            // A prefix ending in an unterminated record can only be extended
            // by re-reading that record, so it is not reused.
            Some(index)
                if index.valid_bytes <= len
                    && (index.valid_bytes == 0 || index.guard.last() == Some(&b'\n')) =>
            {
                let guard_start = index.valid_bytes - index.guard.len() as u64;
                let mut observed = vec![0; index.guard.len()];
                file.seek(SeekFrom::Start(guard_start))?;
                file.read_exact(&mut observed)?;
                observed == index.guard
            }
            _ => false,
        };
        if !reusable {
            *cached = None;
        }
        let index = cached.get_or_insert_with(|| RunIndex {
            next_line: 1,
            ..RunIndex::default()
        });
        let mut tail = Vec::with_capacity((len - index.valid_bytes) as usize);
        file.seek(SeekFrom::Start(index.valid_bytes))?;
        file.read_to_end(&mut tail)?;
        self.append_parsed_bytes
            .fetch_add(tail.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let parsed = match parse_runs(&tail, &index.ids, index.next_line) {
            Ok(parsed) => parsed,
            Err(error) => {
                // Leave no half-updated index behind; the next call re-parses.
                *cached = None;
                return Err(error);
            }
        };
        let consumed = &tail[..parsed.valid_bytes];
        index.guard.extend_from_slice(consumed);
        let excess = index.guard.len().saturating_sub(INDEX_GUARD_BYTES);
        index.guard.drain(..excess);
        index.valid_bytes += parsed.valid_bytes as u64;
        index.next_line += parsed.runs.len();
        index
            .ids
            .extend(parsed.runs.into_iter().map(|run| run.run_id().clone()));
        Ok(index.valid_bytes + (tail.len() - consumed.len()) as u64)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl RunStore for JsonlRunStore {
    fn append(&self, run: &SearchRun) -> Result<()> {
        use std::io::{Seek as _, SeekFrom, Write as _};

        let line = run_line(run)?;
        let mut cached = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let _file_lock = self.lock_file()?;
        let len = self.refresh_index(&mut cached)?;
        let index = cached
            .as_mut()
            .expect("refresh_index always fills the index");
        if index.ids.contains(run.run_id()) {
            return Err(RunStoreError::DuplicateRunId {
                run_id: run.run_id().clone(),
            });
        }

        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path())?;
        if index.valid_bytes < len {
            file.set_len(index.valid_bytes)?;
        }
        file.seek(SeekFrom::End(0))?;
        let mut written = Vec::with_capacity(line.len() + 1);
        if index.valid_bytes > 0 && index.guard.last() != Some(&b'\n') {
            written.push(b'\n');
        }
        written.extend_from_slice(line.as_bytes());
        if let Err(error) = file.write_all(&written).and_then(|()| file.sync_all()) {
            *cached = None;
            return Err(error.into());
        }
        index.record_appended(&written, run.run_id().clone());
        Ok(())
    }

    fn list(&self) -> Result<Vec<SearchRun>> {
        let _guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let _file_lock = self.lock_file()?;
        Ok(self.read()?.runs)
    }

    fn get(&self, run_id: &RunId) -> Result<Option<SearchRun>> {
        use std::io::{BufRead as _, BufReader};

        let mut cached = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let _file_lock = self.lock_file()?;
        self.refresh_index(&mut cached)?;
        let valid_bytes = {
            let index = cached
                .as_ref()
                .expect("refresh_index always fills the index");
            if !index.ids.contains(run_id) {
                return Ok(None);
            }
            index.valid_bytes
        };
        let file = match std::fs::File::open(self.path()) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        let mut offset: u64 = 0;
        let mut line_number: usize = 1;
        while offset < valid_bytes {
            buf.clear();
            let read = reader.read_until(b'\n', &mut buf)?;
            if read == 0 {
                break;
            }
            offset += read as u64;
            let content = trim_line_end(&buf);
            let run = decode_run(content).map_err(|detail| RunStoreError::InvalidRecord {
                line: line_number,
                detail,
            })?;
            if run.run_id() == run_id {
                return Ok(Some(run));
            }
            line_number += 1;
        }
        Ok(None)
    }

    fn list_for_query(&self, query_id: &QueryId) -> Result<Vec<SearchRun>> {
        use std::io::{BufRead as _, BufReader};

        let _guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let _file_lock = self.lock_file()?;
        let file = match std::fs::File::open(self.path()) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        let mut seen = BTreeSet::new();
        let mut matched = Vec::new();
        let mut line_number: usize = 1;
        loop {
            buf.clear();
            let read = reader.read_until(b'\n', &mut buf)?;
            if read == 0 {
                break;
            }
            let terminated = buf.last() == Some(&b'\n');
            let content = trim_line_end(&buf);
            let run = match decode_run(content) {
                Ok(run) => run,
                Err(_)
                    if !terminated
                        && serde_json::from_slice::<serde_json::Value>(content).is_err() =>
                {
                    break;
                }
                Err(detail) => {
                    return Err(RunStoreError::InvalidRecord {
                        line: line_number,
                        detail,
                    });
                }
            };
            if !seen.insert(run.run_id().clone()) {
                return Err(RunStoreError::InvalidRecord {
                    line: line_number,
                    detail: format!("duplicate run ID `{}`", run.run_id()),
                });
            }
            if run.query_id() == query_id {
                matched.push(run);
            }
            line_number += 1;
        }
        Ok(matched)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn trim_line_end(line: &[u8]) -> &[u8] {
    let mut slice = line;
    if slice.last() == Some(&b'\n') {
        slice = &slice[..slice.len() - 1];
    }
    if slice.last() == Some(&b'\r') {
        slice = &slice[..slice.len() - 1];
    }
    slice
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Default)]
struct ParsedRuns {
    runs: Vec<SearchRun>,
    valid_bytes: usize,
}

/// Parse complete JSONL records from `bytes`, rejecting IDs that repeat within
/// `bytes` or already appear in `existing`. Line numbers in errors start at
/// `first_line`. An unterminated trailing fragment that is not JSON is a torn
/// write and stops parsing; `valid_bytes` then excludes it.
#[cfg(not(target_arch = "wasm32"))]
fn parse_runs(bytes: &[u8], existing: &BTreeSet<RunId>, first_line: usize) -> Result<ParsedRuns> {
    let mut parsed = ParsedRuns::default();
    let mut seen = BTreeSet::new();
    let mut start = 0;
    let mut line_number = first_line;

    while start < bytes.len() {
        let newline = bytes[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| start + offset);
        let terminated = newline.is_some();
        let content_end = newline.unwrap_or(bytes.len());
        let mut content = &bytes[start..content_end];
        if content.last() == Some(&b'\r') {
            content = &content[..content.len() - 1];
        }

        let run = match decode_run(content) {
            Ok(run) => run,
            Err(_)
                if !terminated && serde_json::from_slice::<serde_json::Value>(content).is_err() =>
            {
                parsed.valid_bytes = start;
                return Ok(parsed);
            }
            Err(detail) => {
                return Err(RunStoreError::InvalidRecord {
                    line: line_number,
                    detail,
                });
            }
        };
        if existing.contains(run.run_id()) || !seen.insert(run.run_id().clone()) {
            return Err(RunStoreError::InvalidRecord {
                line: line_number,
                detail: format!("duplicate run ID `{}`", run.run_id()),
            });
        }
        parsed.runs.push(run);
        start = newline.map_or(bytes.len(), |offset| offset + 1);
        parsed.valid_bytes = start;
        line_number += 1;
    }

    Ok(parsed)
}

#[cfg(not(target_arch = "wasm32"))]
fn decode_run(content: &[u8]) -> std::result::Result<SearchRun, String> {
    let run: SearchRun = serde_json::from_slice(content).map_err(|error| error.to_string())?;
    run.validate().map_err(|error| error.to_string())?;
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_retrieval::{
        DatasetRef, DatasetSelector, ResolvedDataset, RunProvenance, SearchConfig, SearchHit,
        SearchOutcome,
    };

    fn run(run_id: &str, query_id: &str) -> SearchRun {
        let dataset = DatasetRef::new(
            "dataset-1".into(),
            "connection-1".into(),
            "documents",
            DatasetSelector::Head,
        );
        SearchRun::new(
            run_id.into(),
            query_id.into(),
            SearchConfig::full_text(dataset, "frozen query text", 5),
            ResolvedDataset::new("dataset-1".into(), 7),
            RunProvenance::FixtureDeclared {
                fixture_id: "fixture-1".into(),
            },
            None,
            SearchOutcome::succeeded(vec![SearchHit::new("record-1".into(), Some(1.0))]),
            Vec::new(),
        )
        .unwrap()
    }

    fn run_ids(runs: &[SearchRun]) -> Vec<&str> {
        runs.iter().map(|run| run.run_id().as_str()).collect()
    }

    #[test]
    fn memory_preserves_append_order_and_supports_id_lookups() {
        let store = MemoryRunStore::default();
        let first = run("run-1", "query-1");
        let second = run("run-2", "query-2");
        let same_config = run("run-3", "query-1");

        store.append(&first).unwrap();
        store.append(&second).unwrap();
        store.append(&same_config).unwrap();

        assert_eq!(run_ids(&store.list().unwrap()), ["run-1", "run-2", "run-3"]);
        assert_eq!(store.get(&"run-2".into()).unwrap(), Some(second));
        assert_eq!(store.get(&"missing".into()).unwrap(), None);
        assert_eq!(
            run_ids(&store.list_for_query(&"query-1".into()).unwrap()),
            ["run-1", "run-3"]
        );
        assert!(store.list_for_query(&"missing".into()).unwrap().is_empty());
    }

    #[test]
    fn duplicate_ids_never_replace_a_frozen_run() {
        let store = MemoryRunStore::default();
        let original = run("run-1", "query-1");
        store.append(&original).unwrap();

        let different = run("run-1", "query-2");
        assert!(matches!(
            store.append(&different),
            Err(RunStoreError::DuplicateRunId { run_id }) if run_id.as_str() == "run-1"
        ));
        assert_eq!(store.list().unwrap(), vec![original]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn concurrent_memory_duplicates_have_exactly_one_winner() {
        use std::sync::{Arc, Barrier};

        let store = Arc::new(MemoryRunStore::default());
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let store = Arc::clone(&store);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    store.append(&run("run-1", "query-1"))
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .filter(|result| result.is_err())
                .all(|result| { matches!(result, Err(RunStoreError::DuplicateRunId { .. })) })
        );
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn jsonl_round_trips_canonical_lines_in_append_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlRunStore::new(dir.path().join("runs"));
        let first = run("run-1", "query-1");
        let second = run("run-2", "query-1");
        store.append(&first).unwrap();
        store.append(&second).unwrap();

        assert!(matches!(
            store.append(&run("run-1", "other-query")),
            Err(RunStoreError::DuplicateRunId { .. })
        ));
        let text = std::fs::read_to_string(store.path()).unwrap();
        let expected = format!(
            "{}{}",
            run_line(&first).unwrap(),
            run_line(&second).unwrap()
        );
        assert_eq!(text.replace("\r\n", "\n"), expected.replace("\r\n", "\n"));
        assert!(!text.contains(dir.path().to_str().unwrap()));

        let reopened = JsonlRunStore::new(dir.path().join("runs"));
        assert_eq!(reopened.list().unwrap(), vec![first, second.clone()]);
        assert_eq!(reopened.get(&"run-2".into()).unwrap(), Some(second));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn jsonl_appends_decode_only_bytes_written_since_the_last_append() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlRunStore::new(dir.path());
        let parsed = || {
            store
                .append_parsed_bytes
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        for index in 0..50 {
            store
                .append(&run(&format!("run-{index}"), "query-1"))
                .unwrap();
        }
        // Every byte was written by this instance, so nothing was re-read.
        assert_eq!(parsed(), 0);
        assert!(matches!(
            store.append(&run("run-7", "query-1")),
            Err(RunStoreError::DuplicateRunId { .. })
        ));

        // A second instance appends; the first decodes only that new line.
        let other = JsonlRunStore::new(dir.path());
        let foreign = run("run-foreign", "query-2");
        other.append(&foreign).unwrap();
        let foreign_len = run_line(&foreign).unwrap().len() as u64;
        store.append(&run("run-50", "query-1")).unwrap();
        assert_eq!(parsed(), foreign_len);
        assert!(matches!(
            store.append(&run("run-foreign", "query-1")),
            Err(RunStoreError::DuplicateRunId { .. })
        ));
        assert_eq!(store.list().unwrap().len(), 52);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn jsonl_rewritten_file_forces_a_full_reparse_before_appending() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlRunStore::new(dir.path());
        store.append(&run("run-1", "query-1")).unwrap();
        store.append(&run("run-2", "query-1")).unwrap();
        // Replace the file wholesale with a different run history.
        std::fs::write(store.path(), run_line(&run("run-9", "query-9")).unwrap()).unwrap();

        store.append(&run("run-1", "query-1")).unwrap();
        assert_eq!(run_ids(&store.list().unwrap()), ["run-9", "run-1"]);
        assert!(matches!(
            store.append(&run("run-9", "query-1")),
            Err(RunStoreError::DuplicateRunId { .. })
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn jsonl_recovers_only_an_unterminated_torn_tail() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let store = JsonlRunStore::new(dir.path());
        store.append(&run("run-1", "query-1")).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(store.path())
            .unwrap();
        file.write_all(b"{\"run_id\":\"torn").unwrap();
        file.sync_all().unwrap();

        assert_eq!(run_ids(&store.list().unwrap()), ["run-1"]);
        store.append(&run("run-2", "query-1")).unwrap();
        assert_eq!(run_ids(&store.list().unwrap()), ["run-1", "run-2"]);
        let text = std::fs::read_to_string(store.path()).unwrap();
        assert!(!text.contains("torn"));
        assert_eq!(text.replace("\r\n", "\n").lines().count(), 2);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn jsonl_rejects_malformed_complete_lines_without_appending() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let store = JsonlRunStore::new(dir.path());
        store.append(&run("run-1", "query-1")).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(store.path())
            .unwrap();
        file.write_all(b"{\"run_id\":\"incomplete\"}\n").unwrap();
        file.sync_all().unwrap();
        let before = std::fs::read_to_string(store.path()).unwrap();

        assert!(matches!(
            store.list(),
            Err(RunStoreError::InvalidRecord { line: 2, .. })
        ));
        assert!(matches!(
            store.append(&run("run-2", "query-1")),
            Err(RunStoreError::InvalidRecord { line: 2, .. })
        ));
        let after = std::fs::read_to_string(store.path()).unwrap();
        assert_eq!(after.replace("\r\n", "\n"), before.replace("\r\n", "\n"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn jsonl_rejects_complete_invalid_json_even_without_a_newline() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlRunStore::new(dir.path());
        store.list().unwrap();
        std::fs::write(store.path(), b"{\"run_id\":\"incomplete\"}").unwrap();

        assert!(matches!(
            store.list(),
            Err(RunStoreError::InvalidRecord { line: 1, .. })
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn jsonl_delimits_an_otherwise_complete_unterminated_record_before_appending() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlRunStore::new(dir.path());
        let first = run("run-1", "query-1");
        store.list().unwrap();
        let line = run_line(&first).unwrap();
        std::fs::write(store.path(), line.strip_suffix('\n').unwrap()).unwrap();

        assert_eq!(store.list().unwrap(), vec![first.clone()]);
        store.append(&run("run-2", "query-1")).unwrap();
        assert_eq!(run_ids(&store.list().unwrap()), ["run-1", "run-2"]);
        let text = std::fs::read_to_string(store.path()).unwrap();
        assert!(!text.replace("\r\n", "\n").contains("}\n\n{"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn jsonl_accepts_crlf_and_keeps_new_writes_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlRunStore::new(dir.path());
        let first = run("run-1", "query-1");
        let second = run("run-2", "query-2");
        store.append(&first).unwrap();
        store.append(&second).unwrap();
        let lf = std::fs::read_to_string(store.path()).unwrap();
        std::fs::write(store.path(), lf.replace("\n", "\r\n")).unwrap();

        assert_eq!(store.list().unwrap(), vec![first.clone(), second.clone()]);
        let third = run("run-3", "query-2");
        store.append(&third).unwrap();
        let text = std::fs::read_to_string(store.path()).unwrap();
        let expected = format!(
            "{}{}{}",
            run_line(&first).unwrap(),
            run_line(&second).unwrap(),
            run_line(&third).unwrap()
        );
        assert_eq!(text.replace("\r\n", "\n"), expected.replace("\r\n", "\n"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn hostile_run_ids_cannot_choose_files_outside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("runs");
        let store = JsonlRunStore::new(&root);
        for (index, id) in [
            "../../outside",
            "/absolute/path",
            "C:\\outside",
            "a/b",
            "\0",
        ]
        .into_iter()
        .enumerate()
        {
            let run = run(id, &format!("query-{index}"));
            store.append(&run).unwrap();
            assert_eq!(store.get(&id.into()).unwrap(), Some(run));
        }

        assert_eq!(store.path(), root.join(SEARCH_RUNS_FILE_NAME));
        assert_eq!(store.list().unwrap().len(), 5);
        assert!(!dir.path().join("outside").exists());
        assert!(!dir.path().join("outside.jsonl").exists());
        assert!(
            std::fs::read_dir(&root).unwrap().all(|entry| entry
                .unwrap()
                .file_type()
                .unwrap()
                .is_file())
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn concurrent_jsonl_duplicates_have_exactly_one_winner_across_instances() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let root = Arc::new(dir.path().join("runs"));
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let root = Arc::clone(&root);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let store = JsonlRunStore::new(root.as_path());
                    barrier.wait();
                    store.append(&run("run-1", "query-1"))
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .filter(|result| result.is_err())
                .all(|result| { matches!(result, Err(RunStoreError::DuplicateRunId { .. })) })
        );
        assert_eq!(JsonlRunStore::new(root.as_path()).list().unwrap().len(), 1);
    }
}
