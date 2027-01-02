//! Boards: results pinned as charts, figures or tables that run their own
//! read again.
//!
//! - [`store`] keeps the boards of this computer in one file.
//! - [`params`] turns the shared filters of a board into typed values in SQL.
//! - [`run`] reads a tile and says how far its data can be trusted.
//! - [`present`] turns read tiles into a report, a digest or a shared page.
//! - [`share`] is what the team server gets, and what it asks for.

pub mod params;
pub mod present;
pub mod run;
pub mod share;
pub mod store;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionProfile, DatabaseType, DisplayMessage};
use sqlly_lang::sqllex::split_statements;
use uuid::Uuid;

use crate::analytics::kpi::Aggregate;
use crate::notebook::params::ParameterDef;
use crate::report::chart::ChartSpec;
use crate::report::format::ValueFormat;

pub use store::BoardStore;

pub const MAX_NAME: usize = 200;
pub const MAX_BOARDS: usize = 1_000;
pub const MAX_TILES: usize = 60;
pub const MAX_PARAMETERS: usize = 20;
pub const MAX_SQL_BYTES: usize = 256 * 1024;
/// Rows a table tile shows unless the person asks for another number.
pub const DEFAULT_TABLE_ROWS: usize = 20;
pub const MAX_TABLE_ROWS: usize = 500;
/// The shortest time between two reads a tile starts by itself.
pub const MIN_REFRESH_SECS: u64 = 30;

/// A named set of tiles that read one connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Board {
    pub id: Uuid,
    pub name: String,
    /// The connection it reads. `None` when an older version saved the
    /// charts without one.
    #[serde(default)]
    pub connection_id: Option<Uuid>,
    /// That connection's name when the board was made, to say what is missing
    /// once it is deleted.
    #[serde(default)]
    pub connection_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<ParameterDef>,
    #[serde(default)]
    pub tiles: Vec<Tile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<Digest>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Goes up with every change.
    #[serde(default)]
    pub revision: u64,
}

/// One read and how to show it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tile {
    pub id: Uuid,
    pub title: String,
    pub sql: String,
    /// The database it runs in, when not the connection's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    pub view: TileView,
    /// Takes a whole row instead of its share of one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wide: bool,
    /// Seconds between reads it starts by itself; `None` reads only when
    /// asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_secs: Option<u64>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
// A board holds a few dozen at most.
#[allow(clippy::large_enum_variant)]
pub enum TileView {
    Chart {
        chart: ChartSpec,
        /// Settings of the results grid the chart cannot hold, as its own
        /// directive line, so opening the tile there shows the same chart.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grid_directive: Option<String>,
    },
    Figure {
        /// `None` counts rows.
        column: Option<String>,
        aggregate: Aggregate,
        #[serde(default)]
        format: ValueFormat,
    },
    Table {
        rows: usize,
    },
}

/// Where a board's digest goes. The channel names a credential entry and
/// never holds the secret itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Digest {
    pub channel: crate::delivery::Channel,
    #[serde(default)]
    pub format: DigestFormat,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestFormat {
    #[default]
    Pdf,
    Images,
}

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum BoardError {
    #[error("there is no board {0:?}")]
    NoBoard(String),
    #[error("more than one board is called {0:?}")]
    Ambiguous(String),
    #[error("the tile is no longer on the board")]
    NoTile,
    #[error("a name is needed, with at most 200 characters")]
    Name,
    #[error("a board called {0:?} is already there for this connection")]
    NameTaken(String),
    #[error("the query is empty or too long")]
    Sql,
    #[error("only read-only queries can be pinned: {0}")]
    NotARead(String),
    #[error("the result comes from a script, and which statement made it is not certain")]
    WhichStatement,
    #[error("the limit is reached")]
    Full,
    #[error("the boards file was written by a newer version of SQLly")]
    Newer,
    #[error("the boards file cannot be read: {0}")]
    Unreadable(String),
    #[error("the boards file cannot be written: {0}")]
    Unsaved(String),
}

impl BoardError {
    #[must_use]
    pub fn message(&self) -> DisplayMessage {
        let english = self.to_string();
        match self {
            Self::NoBoard(name) => DisplayMessage::new("workbench.boards.error_no_board", english)
                .with_arg("name", name),
            Self::Ambiguous(name) => {
                DisplayMessage::new("workbench.boards.error_ambiguous", english)
                    .with_arg("name", name)
            }
            Self::NoTile => DisplayMessage::new("workbench.boards.error_no_tile", english),
            Self::Name => DisplayMessage::new("workbench.boards.error_name", english),
            Self::NameTaken(name) => {
                DisplayMessage::new("workbench.boards.error_name_taken", english)
                    .with_arg("name", name)
            }
            Self::Sql => DisplayMessage::new("workbench.boards.error_sql", english),
            Self::NotARead(reason) => {
                DisplayMessage::new("workbench.boards.error_not_a_read", english)
                    .with_arg("reason", reason)
            }
            Self::WhichStatement => {
                DisplayMessage::new("workbench.boards.error_which_statement", english)
            }
            Self::Full => DisplayMessage::new("workbench.boards.error_full", english),
            Self::Newer => DisplayMessage::new("workbench.boards.error_newer", english),
            Self::Unreadable(detail) => {
                DisplayMessage::new("workbench.boards.error_unreadable", english)
                    .with_arg("detail", detail)
            }
            Self::Unsaved(detail) => DisplayMessage::new("workbench.boards.error_unsaved", english)
                .with_arg("detail", detail),
        }
    }
}

impl Board {
    #[must_use]
    pub fn new(name: impl Into<String>, connection_id: Option<Uuid>, connection: &str) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            connection_id,
            connection_name: connection.to_string(),
            parameters: Vec::new(),
            tiles: Vec::new(),
            digest: None,
            created_at: now,
            updated_at: now,
            revision: 0,
        }
    }

    #[must_use]
    pub fn tile(&self, id: Uuid) -> Option<&Tile> {
        self.tiles.iter().find(|t| t.id == id)
    }

    /// How often every tile reads by itself, when they all do so alike.
    #[must_use]
    pub fn common_refresh(&self) -> Option<Option<u64>> {
        let first = self.tiles.first()?.refresh_secs;
        self.tiles
            .iter()
            .all(|t| t.refresh_secs == first)
            .then_some(first)
    }

    /// Add `tile` and declare the filters its SQL names. It reads as often as
    /// the others when it has no interval of its own.
    pub fn pin(&mut self, mut tile: Tile, engine: DatabaseType) -> Result<(), BoardError> {
        if self.tiles.len() >= MAX_TILES {
            return Err(BoardError::Full);
        }
        self.declare(&tile.sql, engine)?;
        if tile.refresh_secs.is_none() {
            tile.refresh_secs = self.common_refresh().flatten();
        }
        self.tiles.push(tile);
        Ok(())
    }

    fn declare(&mut self, sql: &str, engine: DatabaseType) -> Result<(), BoardError> {
        for def in params::undeclared(engine, sql, &self.parameters) {
            if self.parameters.len() >= MAX_PARAMETERS {
                return Err(BoardError::Full);
            }
            self.parameters.push(def);
        }
        Ok(())
    }

    /// Change what a tile shows, and what it asks when `sql` is new. The new
    /// text is checked like a new tile's.
    pub fn edit_tile(
        &mut self,
        id: Uuid,
        title: &str,
        sql: &str,
        view: TileView,
        engine: DatabaseType,
    ) -> Result<(), BoardError> {
        let title = checked_name(title)?;
        let at = self
            .tiles
            .iter()
            .position(|t| t.id == id)
            .ok_or(BoardError::NoTile)?;
        if self.tiles[at].sql != sql {
            let sql = checked_sql(sql, engine)?;
            self.declare(&sql, engine)?;
            self.tiles[at].sql = sql;
            self.forget_unused_parameters(engine);
        }
        self.tiles[at].title = title;
        self.tiles[at].view = view;
        Ok(())
    }

    /// Move a tile `by` places, stopping at the ends.
    pub fn move_tile(&mut self, id: Uuid, by: isize) -> Result<(), BoardError> {
        let at = self
            .tiles
            .iter()
            .position(|t| t.id == id)
            .ok_or(BoardError::NoTile)?;
        let to = at.saturating_add_signed(by).min(self.tiles.len() - 1);
        let tile = self.tiles.remove(at);
        self.tiles.insert(to, tile);
        Ok(())
    }

    /// Drop the filters no tile uses any more.
    pub fn forget_unused_parameters(&mut self, engine: DatabaseType) {
        let tiles = &self.tiles;
        self.parameters.retain(|def| {
            let one = std::slice::from_ref(def);
            tiles
                .iter()
                .any(|tile| !params::uses(engine, &tile.sql, one).is_empty())
        });
    }

    /// Set how often every tile reads by itself.
    pub fn set_refresh(&mut self, secs: Option<u64>) {
        for tile in &mut self.tiles {
            tile.refresh_secs = secs.map(|s| s.max(MIN_REFRESH_SECS));
        }
    }
}

impl Tile {
    /// A tile over one statement. Refuses anything that is not a read.
    pub fn new(
        title: &str,
        sql: &str,
        engine: DatabaseType,
        view: TileView,
    ) -> Result<Self, BoardError> {
        let sql = checked_sql(sql, engine)?;
        Ok(Self {
            id: Uuid::new_v4(),
            title: checked_name(title)?,
            sql,
            database: None,
            view,
            wide: false,
            refresh_secs: None,
            created_at: Utc::now(),
            last_read_at: None,
        })
    }

    /// The connection as this tile uses it: read-only, which the server
    /// enforces too where it can.
    #[must_use]
    pub fn target(&self, profile: &ConnectionProfile) -> ConnectionProfile {
        let mut profile = profile.clone();
        profile.block_all_but_select = true;
        profile.enforce_read_only = true;
        if let Some(database) = self.database.as_ref().filter(|d| !d.is_empty()) {
            profile.database = Some(database.clone());
        }
        profile
    }
}

/// `name` without surrounding blanks, when it can be one.
pub fn checked_name(name: &str) -> Result<String, BoardError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(BoardError::Name);
    }
    Ok(name.to_string())
}

/// `sql` when a tile may hold it: one statement that only reads.
pub fn checked_sql(sql: &str, engine: DatabaseType) -> Result<String, BoardError> {
    let sql = sql.trim();
    if sql.is_empty() || sql.len() > MAX_SQL_BYTES {
        return Err(BoardError::Sql);
    }
    let judged = params::with_stand_ins(engine, sql);
    let verdict = sqlly_intel::query::safety::classify_select_only_for(engine, &judged);
    if !verdict.select_only {
        return Err(BoardError::NotARead(verdict.reason.unwrap_or_default()));
    }
    if statements(sql, engine).len() != 1 {
        return Err(BoardError::WhichStatement);
    }
    Ok(sql.to_string())
}

fn statements(sql: &str, engine: DatabaseType) -> Vec<String> {
    if engine.is_kql() || engine.is_dax() || engine.is_command_engine() {
        return vec![sql.trim().to_string()];
    }
    if engine.is_document_store() {
        return sqlly_lang::docstore::statement_spans(engine, sql)
            .into_iter()
            .map(|(start, end)| sql[start..end].to_string())
            .collect();
    }
    split_statements(sql, engine.family())
        .into_iter()
        .map(|s| s.text.trim().to_string())
        .filter(|s| !params::is_blank_code(engine, s))
        .collect()
}

/// `one` with the masks that `mask=` lines anywhere in `script` ask for. The
/// results grid applies them to every result of the script, so a tile cut out
/// of it must not lose them.
fn with_masks_of(script: &str, one: &str) -> String {
    let own = run::asked_in(one);
    let mut sql = String::new();
    for column in run::asked_in(script) {
        if !own.contains(&column) {
            sql.push_str(&format!("-- sqlly format: column={column}; mask=0/0\n"));
        }
    }
    sql.push_str(one);
    sql
}

/// The statement that made result number `slot` of a run of `sql`. Only
/// certain when every statement is a read, so that each made one result.
pub fn statement_of_result(
    sql: &str,
    slot: usize,
    engine: DatabaseType,
) -> Result<String, BoardError> {
    let all = statements(sql, engine);
    if all.len() == 1 && slot == 0 {
        return checked_sql(&with_masks_of(sql, &all[0]), engine);
    }
    let every_one_reads = all.iter().all(|s| checked_sql(s, engine).is_ok());
    match all.get(slot) {
        Some(one) if every_one_reads => checked_sql(&with_masks_of(sql, one), engine),
        _ => Err(BoardError::WhichStatement),
    }
}

/// Whether a board on `engine` reads when it is opened. A warehouse bills for
/// each read, so there only a click or a set interval starts one.
#[must_use]
pub fn reads_on_open(engine: DatabaseType) -> bool {
    !engine.is_cloud_warehouse()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn figure() -> TileView {
        TileView::Figure {
            column: None,
            aggregate: Aggregate::Count,
            format: ValueFormat::default(),
        }
    }

    #[test]
    fn only_one_read_can_be_pinned() {
        let pin = |sql| Tile::new("t", sql, DatabaseType::Postgres, figure());
        assert!(pin("select 1").is_ok());
        assert!(pin("select 1;\n-- done").is_ok());
        for sql in [
            "delete from orders",
            "with gone as (delete from orders returning *) select * from gone",
            "select 1; drop table orders",
        ] {
            assert!(matches!(pin(sql), Err(BoardError::NotARead(_))), "{sql}");
        }
        assert_eq!(pin("select 1; select 2"), Err(BoardError::WhichStatement));
        assert_eq!(pin("  "), Err(BoardError::Sql));
        // `//` and `:true` mean something else in SQL.
        let mongo = "db.a.find({open: true, url: 'http://x;y'})";
        assert!(Tile::new("t", mongo, DatabaseType::MongoDb, figure()).is_ok());
        assert_eq!(
            params::with_stand_ins(DatabaseType::MongoDb, "[{$match: {}}]"),
            "[{$match: {}}]"
        );
        assert_eq!(
            Tile::new("a\nb", "select 1", DatabaseType::Postgres, figure()),
            Err(BoardError::Name)
        );
    }

    #[test]
    fn a_result_of_a_script_pins_its_own_statement() {
        let engine = DatabaseType::Postgres;
        let script = "select 1; select ';' as x; select 3";
        assert_eq!(
            statement_of_result(script, 1, engine).unwrap(),
            "select ';' as x"
        );
        assert_eq!(
            statement_of_result(script, 3, engine),
            Err(BoardError::WhichStatement)
        );
        // A mask of the script holds for each of its results.
        let script = "-- sqlly format: column=card; mask=0/4\nselect 1;\nselect card from p";
        let cut = statement_of_result(script, 1, engine).unwrap();
        assert!(cut.ends_with("select card from p"), "{cut}");
        assert_eq!(run::asked_in(&cut), ["card"]);
        let first = statement_of_result(script, 0, engine).unwrap();
        assert_eq!(first.matches("mask=").count(), 1);
        // The update made no result set, so the numbers do not line up.
        assert_eq!(
            statement_of_result("update t set a = 1; select 2; select 3", 1, engine),
            Err(BoardError::WhichStatement)
        );
    }

    #[test]
    fn a_tile_moves_changes_and_shares_the_boards_interval() {
        let engine = DatabaseType::Postgres;
        let mut board = Board::new("b", None, "c");
        for sql in ["select 1", "select 2", "select 3"] {
            board
                .pin(Tile::new(sql, sql, engine, figure()).unwrap(), engine)
                .unwrap();
        }
        assert_eq!(board.common_refresh(), Some(None));
        board.set_refresh(Some(60));
        board
            .pin(
                Tile::new("4", "select 4", engine, figure()).unwrap(),
                engine,
            )
            .unwrap();
        assert_eq!(board.common_refresh(), Some(Some(60)));
        let first = board.tiles[0].id;
        board.move_tile(first, -1).unwrap();
        assert_eq!(board.tiles[0].id, first);
        board.move_tile(first, 1).unwrap();
        assert_eq!(board.tiles[1].id, first);

        let table = TileView::Table { rows: 5 };
        let write = board.edit_tile(first, "x", "delete from t", table.clone(), engine);
        assert!(matches!(write, Err(BoardError::NotARead(_))));
        assert_eq!(board.tiles[1].sql, "select 1");
        board
            .edit_tile(first, "x", "select $a", table.clone(), engine)
            .unwrap();
        assert_eq!(board.tiles[1].view, table);
        assert_eq!(board.parameters.len(), 1);
        board
            .edit_tile(first, "x", "select 1", table, engine)
            .unwrap();
        assert!(board.parameters.is_empty());
    }

    #[test]
    fn pinning_declares_filters_once_and_forgets_unused_ones() {
        let engine = DatabaseType::Postgres;
        let mut board = Board::new("b", None, "c");
        let tile = |sql| Tile::new("t", sql, engine, figure()).unwrap();
        board
            .pin(tile("select * from o where r = $region"), engine)
            .unwrap();
        board
            .pin(
                tile("select * from p where r = $Region and d > $since"),
                engine,
            )
            .unwrap();
        let names: Vec<&str> = board.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["region", "since"]);
        board.tiles.pop();
        board.forget_unused_parameters(engine);
        assert_eq!(board.parameters.len(), 1);
    }

    #[test]
    fn a_warehouse_board_does_not_read_when_opened() {
        assert!(!reads_on_open(DatabaseType::Snowflake));
        assert!(!reads_on_open(DatabaseType::BigQuery));
        assert!(reads_on_open(DatabaseType::Postgres));
    }

    #[test]
    fn a_board_reads_back_as_it_was_written() {
        let engine = DatabaseType::Postgres;
        let mut board = Board::new("b", Some(Uuid::nil()), "c");
        board
            .pin(
                Tile::new("t", "select $n", engine, TileView::Table { rows: 5 }).unwrap(),
                engine,
            )
            .unwrap();
        board.set_refresh(Some(1));
        assert_eq!(board.tiles[0].refresh_secs, Some(MIN_REFRESH_SECS));
        let text = serde_json::to_string(&board).unwrap();
        assert_eq!(serde_json::from_str::<Board>(&text).unwrap(), board);
    }
}
