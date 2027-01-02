//! The staging database: one SQLite file per import, on this computer.
//!
//! It holds every row that was read, what became of it, and why. It is
//! written before and after each chunk is sent, so after a crash it still
//! says which rows are in the table and which are not certain.

use std::fs::File;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::json::Lists;
use super::profile::{ColumnProfile, Question, questions};
use super::source::{Format, RawRow};
use super::values::convert;
use super::{Cell, ImportError, Reason, Settings, Totals, say};

const PAGE: usize = 2000;
/// `reasons.col` for a reason about the whole row.
const WHOLE_ROW: i64 = -1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowState {
    Waiting,
    Quarantined,
    Skipped,
    Loaded,
    /// Sent, and nobody knows whether the database kept it.
    Unsure,
}

impl RowState {
    fn number(self) -> i64 {
        match self {
            Self::Waiting => 0,
            Self::Quarantined => 1,
            Self::Skipped => 2,
            Self::Loaded => 3,
            Self::Unsure => 4,
        }
    }

    fn from_number(number: i64) -> Self {
        match number {
            0 => Self::Waiting,
            2 => Self::Skipped,
            3 => Self::Loaded,
            4 => Self::Unsure,
            _ => Self::Quarantined,
        }
    }
}

/// Which rows a page shows. `None` is all of them.
pub type RowFilter = Option<RowState>;

#[derive(Clone, Debug, PartialEq)]
pub struct StagedRow {
    /// Position in the staging area, from 1.
    pub n: u64,
    /// Line, sheet row or item in the file.
    pub line: u64,
    pub cells: Vec<Cell>,
    pub state: RowState,
    pub edited: bool,
    /// Column position, or `None` for the whole row, and what is wrong.
    pub reasons: Vec<(Option<usize>, Reason)>,
}

/// Rows that follow each other in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct RowRange {
    pub first_line: u64,
    pub last_line: u64,
    pub rows: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionRef {
    pub id: String,
    pub name: String,
    pub database: Option<String>,
}

/// What the import has done to the target so far.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    /// CREATE TABLE was sent.
    pub table_create_sent: bool,
    /// CREATE TABLE succeeded.
    pub table_created: bool,
    /// The receipt table, once it exists.
    pub receipt: Option<String>,
    /// Chunks up to this one were sent before there was a receipt table.
    #[serde(default)]
    pub receipts_after: u64,
    pub next_chunk: u64,
}

#[derive(Clone, Debug)]
pub struct StageSummary {
    pub id: String,
    pub file: String,
    /// RFC 3339.
    pub created: String,
    pub target: String,
    pub connection: ConnectionRef,
    pub totals: Totals,
    /// Reading the file finished. When false the stage cannot be used.
    pub complete: bool,
}

pub struct Stage {
    id: String,
    path: PathBuf,
    db: Connection,
    file: String,
    format: Format,
    columns: Vec<String>,
    profiles: Vec<ColumnProfile>,
    settings: Settings,
    /// Every row was checked under the current settings.
    checked: bool,
    /// Held while this import is open, so two windows cannot load it twice.
    _lock: File,
}

/// Where staged imports live.
pub fn stage_dir() -> Result<PathBuf, ImportError> {
    if let Some(dir) = std::env::var_os("SQLLY_STAGED_IMPORT_DIR") {
        return Ok(PathBuf::from(dir));
    }
    dirs::data_dir()
        .map(|dir| dir.join("SQLLY").join("staged-imports"))
        .ok_or_else(|| {
            ImportError(say(
                "workbench.staged_import.error.no_data_folder",
                "This computer has no folder for app data.",
                &[],
            ))
        })
}

fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn stage_path(dir: &Path, id: &str) -> Result<PathBuf, ImportError> {
    // The id becomes a file name, and the command line takes it from a person.
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(not_found(id));
    }
    Ok(dir.join(format!("{id}.db")))
}

fn not_found(id: &str) -> ImportError {
    ImportError(say(
        "workbench.staged_import.error.not_found",
        "There is no staged import {id}.",
        &[("id", &id)],
    ))
}

fn lock(path: &Path) -> Result<File, ImportError> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(ImportError(say(
            "workbench.staged_import.error.in_use",
            "This import is open in another window or command.",
            &[],
        ))),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

fn connect(path: &Path) -> Result<Connection, ImportError> {
    let db = Connection::open(path)?;
    db.busy_timeout(std::time::Duration::from_secs(10))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "FULL")?;
    Ok(db)
}

fn put<T: Serialize>(db: &Connection, key: &str, value: &T) -> Result<(), ImportError> {
    db.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, serde_json::to_string(value)?],
    )?;
    Ok(())
}

fn get<T: DeserializeOwned>(db: &Connection, key: &str) -> Result<Option<T>, ImportError> {
    let text: Option<String> = db
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(match text {
        Some(text) => Some(serde_json::from_str(&text)?),
        None => None,
    })
}

fn count(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

fn totals_of(db: &Connection) -> Result<Totals, ImportError> {
    // Written by finish_read, so a lost row shows as a sum that is off.
    let read = match get(db, "rows_read")? {
        Some(rows) => rows,
        None => count(db.query_row("SELECT COUNT(*) FROM rows", [], |r| r.get(0))?),
    };
    let mut totals = Totals {
        read,
        ..Totals::default()
    };
    let mut query = db.prepare("SELECT state, COUNT(*) FROM rows GROUP BY state")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let n = count(row.get(1)?);
        match RowState::from_number(row.get(0)?) {
            RowState::Waiting => totals.waiting = n,
            RowState::Quarantined => totals.quarantined += n,
            RowState::Skipped => totals.skipped = n,
            RowState::Loaded => totals.loaded = n,
            RowState::Unsure => totals.unsure = n,
        }
    }
    Ok(totals)
}

/// Every import that is still on this computer, newest first. An entry that
/// cannot be read is left out of the list and stays on disk.
pub fn list(dir: &Path) -> Result<Vec<StageSummary>, ImportError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "db") {
            continue;
        }
        let Some(id) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
            continue;
        };
        match summary(&path, id) {
            Ok(summary) => out.push(summary),
            Err(error) => tracing::warn!(%error, "a staged import could not be read"),
        }
    }
    out.sort_by(|a, b| b.created.cmp(&a.created));
    Ok(out)
}

fn summary(path: &Path, id: String) -> Result<StageSummary, ImportError> {
    let db = connect(path)?;
    let settings: Settings = get(&db, "settings")?.unwrap_or_default();
    Ok(StageSummary {
        id,
        file: get(&db, "file")?.unwrap_or_default(),
        created: get(&db, "created")?.unwrap_or_default(),
        target: settings.target.label(),
        connection: get(&db, "connection")?.unwrap_or_default(),
        totals: totals_of(&db)?,
        complete: get::<u64>(&db, "rows_read")?.is_some(),
    })
}

/// Delete the staging area. The target table is not touched.
pub fn discard(dir: &Path, id: &str) -> Result<(), ImportError> {
    let path = stage_path(dir, id)?;
    if !path.exists() {
        return Err(not_found(id));
    }
    let held = lock(&path)?;
    for extension in ["db-wal", "db-shm", "db"] {
        match std::fs::remove_file(path.with_extension(extension)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error.into());
            }
            _ => {}
        }
    }
    drop(held);
    let _ = std::fs::remove_file(path.with_extension("lock"));
    Ok(())
}

impl Stage {
    pub fn create(dir: &Path, file: &str, format: &Format) -> Result<Self, ImportError> {
        make_private_dir(dir)?;
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let path = stage_path(dir, &id)?;
        let held = lock(&path)?;
        let db = connect(&path)?;
        db.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE rows (
                 n INTEGER PRIMARY KEY,
                 line INTEGER NOT NULL,
                 cells TEXT NOT NULL,
                 fault TEXT,
                 edited INTEGER NOT NULL DEFAULT 0,
                 state INTEGER NOT NULL DEFAULT 0,
                 chunk INTEGER
             );
             CREATE TABLE reasons (
                 n INTEGER NOT NULL,
                 col INTEGER NOT NULL,
                 reason TEXT NOT NULL,
                 PRIMARY KEY (n, col)
             ) WITHOUT ROWID;",
        )?;
        // A crash while reading only costs reading the file again.
        db.pragma_update(None, "synchronous", "NORMAL")?;
        put(&db, "file", &file)?;
        put(&db, "format", format)?;
        put(&db, "created", &chrono::Utc::now().to_rfc3339())?;
        Ok(Self {
            id,
            path,
            db,
            file: file.to_string(),
            format: format.clone(),
            columns: Vec::new(),
            profiles: Vec::new(),
            settings: Settings::default(),
            checked: false,
            _lock: held,
        })
    }

    pub fn open(dir: &Path, id: &str) -> Result<Self, ImportError> {
        let path = stage_path(dir, id)?;
        if !path.exists() {
            return Err(not_found(id));
        }
        let held = lock(&path)?;
        let db = connect(&path)?;
        let unreadable = || {
            ImportError(say(
                "workbench.staged_import.error.not_finished",
                "Reading this file was interrupted. Discard it and start again; nothing was loaded.",
                &[],
            ))
        };
        if get::<u64>(&db, "rows_read")?.is_none() {
            return Err(unreadable());
        }
        Ok(Self {
            id: id.to_string(),
            path,
            file: get(&db, "file")?.unwrap_or_default(),
            format: get(&db, "format")?.ok_or_else(unreadable)?,
            columns: get(&db, "columns")?.ok_or_else(unreadable)?,
            profiles: get(&db, "profiles")?.unwrap_or_default(),
            settings: get(&db, "settings")?.unwrap_or_default(),
            checked: get(&db, "checked")?.unwrap_or_default(),
            db,
            _lock: held,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The name of the file that was read, without its folder.
    pub fn file(&self) -> &str {
        &self.file
    }

    pub fn format(&self) -> &Format {
        &self.format
    }

    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    pub fn profiles(&self) -> &[ColumnProfile] {
        &self.profiles
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// False after a check that was stopped halfway. The states of the rows
    /// then belong to two different settings, so nothing may be loaded.
    pub fn is_checked(&self) -> bool {
        self.checked
    }

    pub fn questions(&self) -> Vec<Question> {
        questions(&self.profiles, &self.settings)
    }

    /// The lists of a JSON file, with those that were not read.
    pub fn lists(&self) -> Result<Lists, ImportError> {
        Ok(get(&self.db, "lists")?.unwrap_or_default())
    }

    pub(super) fn set_lists(&mut self, lists: &Lists) -> Result<(), ImportError> {
        put(&self.db, "lists", lists)
    }

    pub fn connection(&self) -> Result<ConnectionRef, ImportError> {
        Ok(get(&self.db, "connection")?.unwrap_or_default())
    }

    pub fn set_connection(&mut self, connection: &ConnectionRef) -> Result<(), ImportError> {
        if *connection != self.connection()? {
            self.refuse_after_loading()?;
        }
        put(&self.db, "connection", connection)
    }

    pub fn progress(&self) -> Result<Progress, ImportError> {
        Ok(get(&self.db, "progress")?.unwrap_or_default())
    }

    pub fn set_progress(&mut self, progress: &Progress) -> Result<(), ImportError> {
        put(&self.db, "progress", progress)
    }

    pub fn add_rows(&mut self, rows: &[RawRow]) -> Result<(), ImportError> {
        let tx = self.db.transaction()?;
        {
            let mut insert =
                tx.prepare_cached("INSERT INTO rows (line, cells, fault) VALUES (?1, ?2, ?3)")?;
            for row in rows {
                insert.execute(params![
                    i64::try_from(row.line).unwrap_or(i64::MAX),
                    serde_json::to_string(&row.cells)?,
                    row.fault.as_ref().map(serde_json::to_string).transpose()?,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Reading is over. From here on nothing may be lost in a crash.
    pub fn finish_read(&mut self, columns: &[String]) -> Result<(), ImportError> {
        self.db
            .execute_batch("CREATE INDEX rows_by_state ON rows (state, n)")?;
        self.db.pragma_update(None, "synchronous", "FULL")?;
        self.columns = columns.to_vec();
        put(&self.db, "columns", &self.columns)?;
        let rows: i64 = self
            .db
            .query_row("SELECT COUNT(*) FROM rows", [], |r| r.get(0))?;
        put(&self.db, "rows_read", &count(rows))
    }

    /// Profile every column, take the suggested settings and check the rows.
    /// The first thing to do after [`super::stage_file`].
    pub fn prepare(
        &mut self,
        epoch_1904: bool,
        cancel: &CancellationToken,
    ) -> Result<(), ImportError> {
        self.settings.rules.epoch_1904 = epoch_1904;
        self.profile_columns(cancel)?;
        let mut settings = self.settings.clone();
        settings.columns = self.profiles.iter().map(ColumnProfile::suggest).collect();
        self.apply(settings, cancel)
    }

    /// Count what the columns hold under the current rules.
    pub fn profile_columns(&mut self, cancel: &CancellationToken) -> Result<(), ImportError> {
        let mut profiles: Vec<ColumnProfile> =
            self.columns.iter().map(|c| ColumnProfile::new(c)).collect();
        let typed = self.format.kind.tells_text_from_numbers();
        let mut after = 0;
        loop {
            stop_if(cancel)?;
            let page = self.raw_page(after, false)?;
            let Some(last) = page.last() else { break };
            after = last.n;
            for row in &page {
                // The cells of a row that did not split are not in columns.
                if !matches!(row.fault, None | Some(Reason::TooFew { .. })) {
                    continue;
                }
                for (i, profile) in profiles.iter_mut().enumerate() {
                    let cell = row.cells.get(i).unwrap_or(&Cell::Absent);
                    profile.add(row.line, cell, &self.settings.rules, typed);
                }
            }
        }
        self.profiles = profiles;
        put(&self.db, "profiles", &self.profiles)
    }

    /// Use `settings` from now on, and check every row again that is not
    /// loaded, unsure or skipped.
    pub fn apply(
        &mut self,
        settings: Settings,
        cancel: &CancellationToken,
    ) -> Result<(), ImportError> {
        if self.settings.moves_target(&settings) {
            self.refuse_after_loading()?;
        }
        let reprofile = settings.rules != self.settings.rules;
        self.checked = false;
        put(&self.db, "checked", &false)?;
        put(&self.db, "settings", &settings)?;
        self.settings = settings;
        if reprofile {
            self.profile_columns(cancel)?;
        }
        // A row the database refused gets another chance with new settings.
        self.db
            .execute("DELETE FROM reasons WHERE reason LIKE '{\"refused\":%'", [])?;
        self.check(cancel)
    }

    fn refuse_after_loading(&self) -> Result<(), ImportError> {
        let sent: bool = self.db.query_row(
            "SELECT EXISTS (SELECT 1 FROM rows WHERE state IN (3, 4))",
            [],
            |r| r.get(0),
        )?;
        if sent {
            return Err(ImportError(say(
                "workbench.staged_import.error.target_fixed",
                "Some rows are already in the table, so its name, columns and types cannot change now. Read the file again to load it elsewhere.",
                &[],
            )));
        }
        Ok(())
    }

    /// Rows after `after`: all of them, or only those that can still change.
    fn raw_page(&self, after: u64, open_only: bool) -> Result<Vec<Raw>, ImportError> {
        // The plus keeps SQLite on the row order. With the index on `state` it
        // would sort all that is left of the file for every page.
        let filter = if open_only {
            "AND +state IN (0, 1)"
        } else {
            ""
        };
        let mut query = self.db.prepare_cached(&format!(
            "SELECT n, line, cells, fault, edited, state FROM rows \
             WHERE n > ?1 {filter} ORDER BY n LIMIT {PAGE}"
        ))?;
        let mut rows = query.query([after as i64])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(Raw::read(row)?);
        }
        Ok(out)
    }

    fn check(&mut self, cancel: &CancellationToken) -> Result<(), ImportError> {
        let mut after = 0;
        loop {
            stop_if(cancel)?;
            let page = self.raw_page(after, true)?;
            let Some(last) = page.last() else { break };
            after = last.n;
            let tx = self.db.transaction()?;
            for row in &page {
                store_check(&tx, row, &self.settings)?;
            }
            tx.commit()?;
        }
        self.checked = true;
        put(&self.db, "checked", &true)
    }

    pub fn totals(&self) -> Result<Totals, ImportError> {
        totals_of(&self.db)
    }

    pub fn page(
        &self,
        filter: RowFilter,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<StagedRow>, ImportError> {
        let condition = match filter {
            Some(state) => format!("WHERE state = {}", state.number()),
            None => String::new(),
        };
        let mut query = self.db.prepare_cached(&format!(
            "SELECT n, line, cells, fault, edited, state FROM rows {condition} \
             ORDER BY n LIMIT ?1 OFFSET ?2"
        ))?;
        let mut rows = query.query(params![limit as i64, offset as i64])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(self.with_reasons(Raw::read(row)?)?);
        }
        Ok(out)
    }

    pub fn row(&self, n: u64) -> Result<Option<StagedRow>, ImportError> {
        let raw = self.raw(n)?;
        raw.map(|raw| self.with_reasons(raw)).transpose()
    }

    fn raw(&self, n: u64) -> Result<Option<Raw>, ImportError> {
        let mut query = self
            .db
            .prepare_cached("SELECT n, line, cells, fault, edited, state FROM rows WHERE n = ?1")?;
        let mut rows = query.query([n as i64])?;
        rows.next()?.map(Raw::read).transpose()
    }

    fn with_reasons(&self, raw: Raw) -> Result<StagedRow, ImportError> {
        let mut reasons = Vec::new();
        if raw.state == RowState::Quarantined {
            let mut query = self
                .db
                .prepare_cached("SELECT col, reason FROM reasons WHERE n = ?1 ORDER BY col")?;
            let mut rows = query.query([raw.n as i64])?;
            while let Some(row) = rows.next()? {
                let column: i64 = row.get(0)?;
                let text: String = row.get(1)?;
                reasons.push((usize::try_from(column).ok(), serde_json::from_str(&text)?));
            }
        }
        Ok(StagedRow {
            n: raw.n,
            line: raw.line,
            cells: raw.cells,
            state: raw.state,
            edited: raw.edited,
            reasons,
        })
    }

    /// The most frequent reasons: column, reason, rows.
    pub fn reason_counts(
        &self,
        limit: usize,
    ) -> Result<Vec<(Option<usize>, Reason, u64)>, ImportError> {
        let mut query = self.db.prepare_cached(
            "SELECT r.col, r.reason, COUNT(*) FROM reasons r JOIN rows ON rows.n = r.n \
             WHERE rows.state = 1 GROUP BY r.col, r.reason ORDER BY 3 DESC, 1 LIMIT ?1",
        )?;
        let mut rows = query.query([limit as i64])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let column: i64 = row.get(0)?;
            let text: String = row.get(1)?;
            out.push((
                usize::try_from(column).ok(),
                serde_json::from_str(&text)?,
                count(row.get(2)?),
            ));
        }
        Ok(out)
    }

    /// Replace the cells of a row that is not loaded, and check it again.
    /// Sending the cells back unchanged accepts them as they are shown.
    pub fn edit_row(&mut self, n: u64, cells: &[Cell]) -> Result<RowState, ImportError> {
        let raw = self.open_row(n)?;
        let edited = Raw {
            cells: cells.to_vec(),
            fault: None,
            edited: true,
            ..raw
        };
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE rows SET cells = ?2, fault = NULL, edited = 1 WHERE n = ?1",
            params![n as i64, serde_json::to_string(cells)?],
        )?;
        tx.execute("DELETE FROM reasons WHERE n = ?1", [n as i64])?;
        let state = store_check(&tx, &edited, &self.settings)?;
        tx.commit()?;
        Ok(state)
    }

    /// Put `with` in place of `find` in one column of the quarantined rows.
    /// `find` is the whole value, or empty for cells that show nothing.
    /// Returns the number of rows changed.
    pub fn replace_in_column(
        &mut self,
        column: usize,
        find: &str,
        with: &Cell,
        cancel: &CancellationToken,
    ) -> Result<u64, ImportError> {
        let mut after = 0;
        let mut changed = 0;
        loop {
            stop_if(cancel)?;
            let page = self.raw_page(after, true)?;
            let Some(last) = page.last() else { break };
            after = last.n;
            let tx = self.db.transaction()?;
            for row in page {
                // A row that did not split has no columns to look in.
                if row.state != RowState::Quarantined
                    || !matches!(row.fault, None | Some(Reason::TooFew { .. }))
                    || row
                        .cells
                        .get(column)
                        .and_then(Cell::shown)
                        .unwrap_or_default()
                        != find
                {
                    continue;
                }
                let mut row = row;
                if row.cells.len() <= column {
                    row.cells.resize(column + 1, Cell::Absent);
                }
                row.cells[column] = with.clone();
                row.edited = true;
                tx.execute(
                    "UPDATE rows SET cells = ?2, edited = 1 WHERE n = ?1",
                    params![row.n as i64, serde_json::to_string(&row.cells)?],
                )?;
                tx.execute("DELETE FROM reasons WHERE n = ?1", [row.n as i64])?;
                store_check(&tx, &row, &self.settings)?;
                changed += 1;
            }
            tx.commit()?;
        }
        Ok(changed)
    }

    fn open_row(&self, n: u64) -> Result<Raw, ImportError> {
        self.raw(n)?
            .filter(|raw| {
                matches!(
                    raw.state,
                    RowState::Waiting | RowState::Quarantined | RowState::Skipped
                )
            })
            .ok_or_else(|| {
                ImportError(say(
                    "workbench.staged_import.error.row_fixed",
                    "This row was already sent to the table and cannot change.",
                    &[],
                ))
            })
    }

    /// Leave a row out of the load.
    pub fn skip(&mut self, n: u64) -> Result<(), ImportError> {
        self.open_row(n)?;
        self.db
            .execute("UPDATE rows SET state = 2 WHERE n = ?1", [n as i64])?;
        Ok(())
    }

    /// Leave out every quarantined row.
    pub fn skip_quarantined(&mut self) -> Result<u64, ImportError> {
        Ok(self
            .db
            .execute("UPDATE rows SET state = 2 WHERE state = 1", [])? as u64)
    }

    /// Take a skipped row back and check it.
    pub fn unskip(&mut self, n: u64) -> Result<RowState, ImportError> {
        let raw = self.open_row(n)?;
        let tx = self.db.transaction()?;
        let state = store_check(&tx, &raw, &self.settings)?;
        tx.commit()?;
        Ok(state)
    }

    /// Give the rows the database refused another try as they are.
    pub fn retry_refused(&mut self, cancel: &CancellationToken) -> Result<(), ImportError> {
        self.apply(self.settings.clone(), cancel)
    }

    /// The next rows to send, in file order.
    pub fn next_batch(&self, limit: usize) -> Result<Vec<StagedRow>, ImportError> {
        self.page(Some(RowState::Waiting), 0, limit)
    }

    /// Record the state of the rows of one chunk.
    pub fn mark(&mut self, rows: &[u64], state: RowState, chunk: u64) -> Result<(), ImportError> {
        let chunk = matches!(state, RowState::Unsure | RowState::Loaded).then_some(chunk as i64);
        let tx = self.db.transaction()?;
        {
            let mut update =
                tx.prepare_cached("UPDATE rows SET state = ?2, chunk = ?3 WHERE n = ?1")?;
            for n in rows {
                update.execute(params![*n as i64, state.number(), chunk])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The database refused this row.
    pub fn refuse(&mut self, n: u64, message: &str) -> Result<(), ImportError> {
        let reason = Reason::Refused {
            message: message.chars().take(2000).collect(),
        };
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE rows SET state = 1, chunk = NULL WHERE n = ?1",
            [n as i64],
        )?;
        put_reason(&tx, n, None, &reason)?;
        tx.commit()?;
        Ok(())
    }

    /// Chunks whose fate is unknown, with their number of rows.
    pub fn unsure_chunks(&self) -> Result<Vec<(u64, u64)>, ImportError> {
        let mut query = self.db.prepare(
            "SELECT chunk, COUNT(*) FROM rows WHERE state = 4 GROUP BY chunk ORDER BY chunk",
        )?;
        let mut rows = query.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((count(row.get(0)?), count(row.get(1)?)));
        }
        Ok(out)
    }

    /// Settle an unsure chunk: it is in the table, or it is not.
    pub fn settle(&mut self, chunk: u64, in_table: bool) -> Result<(), ImportError> {
        if in_table {
            self.db.execute(
                "UPDATE rows SET state = 3 WHERE state = 4 AND chunk = ?1",
                [chunk as i64],
            )?;
        } else {
            self.db.execute(
                "UPDATE rows SET state = 0, chunk = NULL WHERE state = 4 AND chunk = ?1",
                [chunk as i64],
            )?;
        }
        Ok(())
    }

    /// Unsure chunks that no receipt can answer for.
    fn chunks_without_receipt(&self) -> Result<Vec<u64>, ImportError> {
        let progress = self.progress()?;
        Ok(self
            .unsure_chunks()?
            .into_iter()
            .map(|(chunk, _)| chunk)
            .filter(|chunk| progress.receipt.is_none() || *chunk <= progress.receipts_after)
            .collect())
    }

    /// Whether only a look in the table can settle some of the unsure rows.
    pub fn needs_a_person(&self) -> Result<bool, ImportError> {
        Ok(!self.chunks_without_receipt()?.is_empty())
    }

    /// Settle by a person's word the chunks that have no receipt, or all of
    /// them when each has one.
    pub fn settle_by_hand(&mut self, in_table: bool) -> Result<(), ImportError> {
        let mut chunks = self.chunks_without_receipt()?;
        if chunks.is_empty() {
            chunks = self.unsure_chunks()?.into_iter().map(|(c, _)| c).collect();
        }
        for chunk in chunks {
            self.settle(chunk, in_table)?;
        }
        Ok(())
    }

    /// Where the rows in `state` are in the file: runs of neighbours, at most
    /// `limit`, and how many runs there are.
    pub fn ranges(
        &self,
        state: RowState,
        limit: usize,
    ) -> Result<(Vec<RowRange>, u64), ImportError> {
        let runs = "SELECT MIN(line) AS low, MAX(line) AS high, COUNT(*) AS many FROM \
                    (SELECT n, line, n - ROW_NUMBER() OVER (ORDER BY n) AS run \
                     FROM rows WHERE state = ?1) GROUP BY run";
        let total: i64 = self.db.query_row(
            &format!("SELECT COUNT(*) FROM ({runs})"),
            [state.number()],
            |r| r.get(0),
        )?;
        let mut query = self
            .db
            .prepare(&format!("{runs} ORDER BY MIN(n) LIMIT {limit}"))?;
        let mut rows = query.query([state.number()])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(RowRange {
                first_line: count(row.get(0)?),
                last_line: count(row.get(1)?),
                rows: count(row.get(2)?),
            });
        }
        Ok((out, count(total)))
    }

    /// Write the rows in `state` as CSV: line, reasons, then the cells as
    /// they are now. Values that a spreadsheet would run as a formula are
    /// guarded, as in every other export.
    pub fn export(
        &self,
        state: RowState,
        out: &mut dyn std::io::Write,
        cancel: &CancellationToken,
    ) -> Result<u64, ImportError> {
        let write = |text: &str, quoted: bool| {
            let text = sqlly_core::formula_guard::guard_text(text);
            if quoted || text.contains([',', '"', '\n', '\r']) || text.is_empty() {
                format!("\"{}\"", text.replace('"', "\"\""))
            } else {
                text.into_owned()
            }
        };
        let field = |text: &str| write(text, false);
        let mut header = vec!["line".to_string(), "reason".to_string()];
        header.extend(self.columns.iter().map(|c| field(c)));
        writeln!(out, "{}", header.join(","))?;
        let mut written = 0u64;
        loop {
            stop_if(cancel)?;
            let page = self.page(Some(state), written, PAGE)?;
            if page.is_empty() {
                break;
            }
            written += page.len() as u64;
            for row in page {
                let reasons: Vec<String> = row
                    .reasons
                    .iter()
                    .map(|(column, reason)| {
                        let text = reason.message().into_fallback();
                        match column.and_then(|c| self.columns.get(c)) {
                            Some(column) => format!("{column}: {text}"),
                            None => text,
                        }
                    })
                    .collect();
                let mut line = vec![row.line.to_string(), field(&reasons.join(" "))];
                let width = self.columns.len().max(row.cells.len());
                for i in 0..width {
                    line.push(match row.cells.get(i) {
                        // Without its quotes the text NULL would be no value.
                        Some(Cell::Quoted(text)) => write(text, true),
                        Some(cell) => cell.shown().map(field).unwrap_or_default(),
                        None => String::new(),
                    });
                }
                writeln!(out, "{}", line.join(","))?;
            }
        }
        out.flush()?;
        Ok(written)
    }
}

struct Raw {
    n: u64,
    line: u64,
    cells: Vec<Cell>,
    fault: Option<Reason>,
    edited: bool,
    state: RowState,
}

impl Raw {
    fn read(row: &rusqlite::Row<'_>) -> Result<Self, ImportError> {
        let cells: String = row.get(2)?;
        let fault: Option<String> = row.get(3)?;
        Ok(Self {
            n: count(row.get(0)?),
            line: count(row.get(1)?),
            cells: serde_json::from_str(&cells)?,
            fault: fault.map(|f| serde_json::from_str(&f)).transpose()?,
            edited: row.get(4)?,
            state: RowState::from_number(row.get(5)?),
        })
    }
}

fn stop_if(cancel: &CancellationToken) -> Result<(), ImportError> {
    if cancel.is_cancelled() {
        Err(ImportError::cancelled())
    } else {
        Ok(())
    }
}

/// What is wrong with a row under `settings`.
fn faults(raw: &Raw, settings: &Settings) -> Vec<(Option<usize>, Reason)> {
    if let Some(fault) = &raw.fault
        && !(settings.rules.fill_short_rows && matches!(fault, Reason::TooFew { .. }))
    {
        return vec![(None, fault.clone())];
    }
    settings
        .mapped()
        .filter_map(|(i, plan)| {
            let cell = raw.cells.get(i).unwrap_or(&Cell::Absent);
            convert(cell, plan, &settings.rules)
                .err()
                .map(|reason| (Some(i), reason))
        })
        .collect()
}

fn put_reason(
    db: &Connection,
    n: u64,
    column: Option<usize>,
    reason: &Reason,
) -> Result<(), ImportError> {
    db.prepare_cached(
        "INSERT INTO reasons (n, col, reason) VALUES (?1, ?2, ?3) \
         ON CONFLICT (n, col) DO UPDATE SET reason = excluded.reason",
    )?
    .execute(params![
        n as i64,
        column.map_or(WHOLE_ROW, |c| c as i64),
        serde_json::to_string(reason)?
    ])?;
    Ok(())
}

/// Check one row and store the outcome.
fn store_check(db: &Connection, raw: &Raw, settings: &Settings) -> Result<RowState, ImportError> {
    let faults = faults(raw, settings);
    let state = if faults.is_empty() {
        RowState::Waiting
    } else {
        RowState::Quarantined
    };
    if raw.state == RowState::Quarantined || !faults.is_empty() {
        db.prepare_cached("DELETE FROM reasons WHERE n = ?1")?
            .execute([raw.n as i64])?;
    }
    for (column, reason) in &faults {
        put_reason(db, raw.n, *column, reason)?;
    }
    if raw.state != state {
        db.prepare_cached("UPDATE rows SET state = ?2 WHERE n = ?1")?
            .execute(params![raw.n as i64, state.number()])?;
    }
    Ok(state)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::staged_import::source::FileKind;
    use crate::staged_import::{Rules, ValueType};

    pub fn csv() -> Format {
        Format {
            kind: FileKind::Delimited,
            encoding: Some("UTF-8".into()),
            delimiter: Some(','),
            has_header: true,
            skip_rows: 0,
            sheet: None,
        }
    }

    /// A stage with columns `id` and `name` from `rows`, checked.
    pub fn staged(rows: &[(&str, &str)]) -> (tempfile::TempDir, Stage) {
        let dir = tempfile::tempdir().unwrap();
        let mut stage = Stage::create(dir.path(), "a.csv", &csv()).unwrap();
        let rows: Vec<RawRow> = rows
            .iter()
            .enumerate()
            .map(|(i, (id, name))| RawRow {
                line: i as u64 + 2,
                cells: vec![Cell::Text((*id).into()), Cell::Text((*name).into())],
                fault: None,
            })
            .collect();
        stage.add_rows(&rows).unwrap();
        stage.finish_read(&["id".into(), "name".into()]).unwrap();
        let cancel = CancellationToken::new();
        stage.prepare(false, &cancel).unwrap();
        let mut settings = stage.settings().clone();
        settings.columns[0].ty = ValueType::Integer;
        settings.target.table = "t".into();
        stage.apply(settings, &cancel).unwrap();
        (dir, stage)
    }

    #[test]
    fn every_row_is_counted_once_whatever_happens_to_it() {
        let (_dir, mut stage) = staged(&[("1", "a"), ("x", "b"), ("3", "c"), ("y", "d")]);
        let check = |stage: &Stage| {
            let totals = stage.totals().unwrap();
            assert!(totals.adds_up(), "{totals:?}");
            assert_eq!(totals.read, 4);
            totals
        };
        assert_eq!(check(&stage).quarantined, 2);
        let state = stage
            .edit_row(2, &[Cell::Text("2".into()), Cell::Text("b".into())])
            .unwrap();
        assert_eq!(state, RowState::Waiting);
        stage.skip(4).unwrap();
        let totals = check(&stage);
        assert_eq!((totals.waiting, totals.skipped), (3, 1));
        stage.mark(&[1, 2], RowState::Unsure, 7).unwrap();
        assert_eq!(check(&stage).unsure, 2);
        stage.settle(7, true).unwrap();
        stage.refuse(3, "no").unwrap();
        let totals = check(&stage);
        assert_eq!((totals.loaded, totals.quarantined), (2, 1));
        assert!(totals.settled());
        assert_eq!(stage.unskip(4).unwrap(), RowState::Quarantined);
        check(&stage);
    }

    #[test]
    fn a_reason_names_its_cell_and_goes_away_when_fixed() {
        let (_dir, mut stage) = staged(&[("1", "a"), ("12a", "b"), ("12a", "c")]);
        let bad = stage.page(Some(RowState::Quarantined), 0, 10).unwrap();
        assert_eq!(bad.len(), 2);
        assert_eq!(
            bad[0].reasons,
            [(
                Some(0),
                Reason::NotType {
                    ty: ValueType::Integer
                }
            )]
        );
        let changed = stage
            .replace_in_column(
                0,
                "12a",
                &Cell::Text("12".into()),
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(changed, 2);
        assert_eq!(stage.totals().unwrap().waiting, 3);
        assert!(stage.reason_counts(5).unwrap().is_empty());
    }

    #[test]
    fn a_reopened_import_knows_what_was_loaded() {
        let (dir, mut stage) = staged(&[("1", "a"), ("2", "b"), ("3", "c"), ("4", "d")]);
        stage.mark(&[1, 2, 4], RowState::Loaded, 1).unwrap();
        let id = stage.id().to_string();
        assert!(Stage::open(dir.path(), &id).is_err(), "still in use");
        drop(stage);
        let mut stage = Stage::open(dir.path(), &id).unwrap();
        let (ranges, runs) = stage.ranges(RowState::Loaded, 10).unwrap();
        assert_eq!(runs, 2);
        assert_eq!(
            ranges[0],
            RowRange {
                first_line: 2,
                last_line: 3,
                rows: 2
            }
        );
        assert_eq!(ranges[1].first_line, 5);
        let mut elsewhere = stage.settings().clone();
        elsewhere.target.table = "other".into();
        assert!(stage.apply(elsewhere, &CancellationToken::new()).is_err());
        assert!(stage.edit_row(1, &[]).is_err());
        drop(stage);
        assert_eq!(list(dir.path()).unwrap()[0].totals.loaded, 3);
        discard(dir.path(), &id).unwrap();
        assert!(list(dir.path()).unwrap().is_empty());
        assert!(discard(dir.path(), "../x").is_err());
    }

    #[test]
    fn a_check_that_was_stopped_blocks_the_load() {
        let (_dir, mut stage) = staged(&[("1", "a")]);
        assert!(crate::staged_import::load::blocked(&stage).is_none());
        let stopped = CancellationToken::new();
        stopped.cancel();
        assert!(stage.apply(stage.settings().clone(), &stopped).is_err());
        assert!(crate::staged_import::load::blocked(&stage).is_some());
        stage.retry_refused(&CancellationToken::new()).unwrap();
        assert!(crate::staged_import::load::blocked(&stage).is_none());
    }

    #[test]
    fn a_stage_that_was_never_finished_cannot_be_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let stage = Stage::create(dir.path(), "a.csv", &csv()).unwrap();
        let id = stage.id().to_string();
        drop(stage);
        assert!(!list(dir.path()).unwrap()[0].complete);
        assert!(Stage::open(dir.path(), &id).is_err());
    }

    #[test]
    fn short_rows_load_only_when_told_to() {
        let dir = tempfile::tempdir().unwrap();
        let mut stage = Stage::create(dir.path(), "a.csv", &csv()).unwrap();
        stage
            .add_rows(&[RawRow {
                line: 2,
                cells: vec![Cell::Text("1".into())],
                fault: Some(Reason::TooFew { have: 1, want: 2 }),
            }])
            .unwrap();
        stage.finish_read(&["a".into(), "b".into()]).unwrap();
        let cancel = CancellationToken::new();
        stage.prepare(false, &cancel).unwrap();
        assert_eq!(stage.totals().unwrap().quarantined, 1);
        let mut settings = stage.settings().clone();
        settings.rules = Rules {
            fill_short_rows: true,
            ..Rules::default()
        };
        stage.apply(settings, &cancel).unwrap();
        assert_eq!(stage.totals().unwrap().waiting, 1);
    }

    #[test]
    fn a_refused_row_is_tried_again_after_a_change() {
        let (_dir, mut stage) = staged(&[("1", "a"), ("2", "b")]);
        stage.refuse(1, "duplicate key").unwrap();
        assert_eq!(stage.totals().unwrap().quarantined, 1);
        stage.retry_refused(&CancellationToken::new()).unwrap();
        assert_eq!(stage.totals().unwrap().waiting, 2);
    }

    #[test]
    fn the_export_keeps_quoted_null_apart_from_no_value() {
        let (_dir, mut stage) = staged(&[("1", "a")]);
        stage
            .edit_row(1, &[Cell::Text("x".into()), Cell::Quoted("NULL".into())])
            .unwrap();
        let mut out = Vec::new();
        stage
            .export(RowState::Quarantined, &mut out, &CancellationToken::new())
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.trim_end().ends_with(",x,\"NULL\""), "{text}");
    }

    #[test]
    fn the_export_can_be_read_back_and_holds_no_formula() {
        let (_dir, stage) = staged(&[("=1+1", "a,\"b\"\nc"), ("2", "ok")]);
        let mut out = Vec::new();
        let written = stage
            .export(RowState::Quarantined, &mut out, &CancellationToken::new())
            .unwrap();
        assert_eq!(written, 1);
        let mut reader = crate::staged_import::delimited::Reader::new(
            out.as_slice(),
            encoding_rs::UTF_8,
            ',',
            false,
        );
        let header = reader.next_record().unwrap().unwrap();
        assert_eq!(header.cells.len(), 4);
        let row = reader.next_record().unwrap().unwrap();
        assert_eq!(row.cells[0].shown(), Some("2"));
        assert_eq!(row.cells[1].shown(), Some("id: Not a whole number."));
        assert_eq!(row.cells[2].shown(), Some("'=1+1"));
        assert_eq!(row.cells[3].shown(), Some("a,\"b\"\nc"));
    }
}
