//! A board for the team server.
//!
//! The person copies a [`SharedBoard`] from the app and pastes it on their
//! team server, which keeps it and never shows it. To draw it, the server
//! starts `sqlly-cli boards render-share` with its own read-only credentials
//! and writes a [`Request`] to it; the answer, a [`Response`], holds only
//! what a visitor may see, plus the data to keep for next time.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionProfile, DatabaseType, MaskingOverrides};
use uuid::Uuid;

use super::params::{resolve, shown};
use super::present::{chart_of, figure_text, label, span};
use super::run::{Reading, Stale, TileData, TileState, figure, tile_key};
use super::{Board, BoardError, MAX_SQL_BYTES, MAX_TABLE_ROWS, MAX_TILES, Tile, TileView};
use crate::masking::MaskingRules;
use crate::notebook::params::{Clock, ParamType, ParameterDef};
use crate::report::format::format_cell;
use crate::report::svg::{ChartOptions, chart_svg};
use crate::report::theme::LIGHT;
use crate::report::{RenderOptions, ReportLabels};

pub const FORMAT: &str = "sqlly-board";
pub const VERSION: u32 = 1;

/// A board without its connection: no server, login, or credential name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SharedBoard {
    pub format: String,
    pub version: u32,
    pub name: String,
    pub engine: DatabaseType,
    /// The database the tiles read when they name none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default)]
    pub parameters: Vec<ParameterDef>,
    pub tiles: Vec<Tile>,
    /// The masking rules of the person who shares it. They hold for every
    /// visitor, on top of those of the server that reads: a column either
    /// side hides is hidden.
    pub masking: MaskingRules,
    #[serde(default)]
    pub masking_overrides: MaskingOverrides,
    /// Columns the person gave a Mask format in Settings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub masked_columns: Vec<String>,
    /// Whether a visitor's click may read new data. Off for a warehouse,
    /// where each read is billed, unless the person turned it on.
    pub visitors_may_read: bool,
}

impl SharedBoard {
    #[must_use]
    pub fn new(
        board: &Board,
        profile: &ConnectionProfile,
        masking: MaskingRules,
        masked_columns: Vec<String>,
        visitors_may_read: Option<bool>,
    ) -> Self {
        Self {
            format: FORMAT.to_string(),
            version: VERSION,
            name: board.name.clone(),
            engine: profile.database_type,
            database: profile.database.clone().filter(|d| !d.is_empty()),
            parameters: board.parameters.clone(),
            tiles: board.tiles.clone(),
            masking,
            masking_overrides: profile.masking.clone(),
            masked_columns,
            visitors_may_read: visitors_may_read
                .unwrap_or_else(|| super::reads_on_open(profile.database_type)),
        }
    }

    /// Refuse a document this version cannot hold to its promise.
    pub fn check(&self) -> Result<(), BoardError> {
        if self.format != FORMAT {
            return Err(BoardError::Unreadable("not a SQLly board".to_string()));
        }
        if self.version > VERSION {
            return Err(BoardError::Newer);
        }
        if self.tiles.is_empty() || self.tiles.len() > MAX_TILES {
            return Err(BoardError::Full);
        }
        for tile in &self.tiles {
            if tile.sql.len() > MAX_SQL_BYTES {
                return Err(BoardError::Sql);
            }
            super::checked_sql(&tile.sql, self.engine)?;
        }
        Ok(())
    }

    /// As a board on `profile`, the server's own connection.
    fn into_board(self, profile: &ConnectionProfile) -> Board {
        let mut board = Board::new(self.name, Some(profile.id.0), "");
        board.parameters = self.parameters;
        board.tiles = self.tiles;
        board
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub board: SharedBoard,
    /// The connection to read, from the credential file: an id or a name.
    pub connection: String,
    /// What the visitor typed, by filter name.
    #[serde(default)]
    pub values: BTreeMap<String, String>,
    /// `false` draws `previous` and reads nothing.
    pub read: bool,
    pub max_rows: usize,
    pub seconds: u64,
    /// Words of the page's language for what a chart prints, by catalog key.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub previous: Vec<Kept>,
}

/// A tile's data as the server keeps it: masked, without the statement.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Kept {
    pub tile: Uuid,
    pub data: TileData,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub filters: Vec<Filter>,
    pub tiles: Vec<TilePart>,
    /// Give these back with the next request.
    pub keep: Vec<Kept>,
    /// Tiles that failed, with the reason, for the server's audit log only.
    pub failures: Vec<(String, String)>,
}

/// One filter field of the page.
#[derive(Debug, Serialize, Deserialize)]
pub struct Filter {
    pub name: String,
    pub label: String,
    /// `text`, `number`, `date`, `range`, `boolean` or `choice`.
    pub input: String,
    pub value: String,
    pub choices: Vec<String>,
    /// The typed value cannot be used, or there is none.
    pub invalid: bool,
}

/// What a visitor sees of one tile. States are flags, so the page says them
/// in the visitor's language.
#[derive(Debug, Serialize, Deserialize)]
pub struct TilePart {
    pub title: String,
    pub span: u8,
    pub read_at: Option<DateTime<Utc>>,
    pub failed: bool,
    /// The data answers other filter values or an earlier text of the query.
    pub other_question: bool,
    pub old: bool,
    pub truncated_at: Option<u64>,
    pub masked: bool,
    /// Nothing is left to show.
    pub all_masked: bool,
    pub body: Option<TileBody>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TileBody {
    /// Drawn here; the only markup in the answer.
    Chart { svg: String },
    Figure {
        /// `None` without a number to show: masked, or no value.
        text: Option<String>,
        value: Option<f64>,
    },
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
        /// Rows left out of `rows`.
        more: usize,
    },
}

/// Answer `request`. `reading` is built by the caller from the server's
/// credentials and masking rules; its board and values are set here, and the
/// sharer's rules are added.
pub async fn answer(
    request: Request,
    mut reading: Reading,
    clock: &(dyn Clock + Sync),
) -> Result<Response, BoardError> {
    request.board.check()?;
    if request.board.engine.connection_kind() != reading.profile.database_type.connection_kind() {
        // The statements were judged and masked as another engine's.
        return Err(BoardError::NotARead(String::new()));
    }
    reading.masking.also = Some((
        request.board.masking.clone(),
        request.board.masking_overrides.clone(),
    ));
    reading
        .masking
        .formats
        .extend(request.board.masked_columns.iter().cloned());
    if reading
        .profile
        .database
        .as_deref()
        .is_none_or(str::is_empty)
    {
        reading.profile.database = request.board.database.clone();
    }
    reading.row_cap = request.max_rows;
    let board = Arc::new(request.board.into_board(&reading.profile));
    let typed = request.values;
    let words = request.labels;
    let labels = ReportLabels::resolve(|key| words.get(key).cloned());
    let values = resolve(&board.parameters, &typed, clock);
    reading.board = Arc::clone(&board);
    reading.values = values.clone();

    let mut states: HashMap<Uuid, TileState> = HashMap::new();
    for mut kept in request.previous {
        // The rules may be stricter than when this was read.
        if let Some(tile) = board.tile(kept.tile) {
            let own = &reading.profile;
            reading.masking.hide_in(&mut kept.data, &tile.sql, own);
        }
        states.entry(kept.tile).or_default().data = Some(Arc::new(kept.data));
    }
    let mut failures = Vec::new();
    if request.read {
        let cancel = reading.cancel.clone();
        let limit = std::time::Duration::from_secs(request.seconds);
        let timer = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(limit).await;
                cancel.cancel();
            })
        };
        let results = reading.all().await;
        // Nobody else cancels, so a cancelled read ran out of time.
        let timed_out = cancel.is_cancelled();
        timer.abort();
        for (id, result) in results {
            let result = match result {
                Err(super::run::TileError::Read(crate::tool_read::ReadError::Cancelled))
                    if timed_out =>
                {
                    Err(super::run::TileError::TimedOut)
                }
                other => other,
            };
            if let (Err(error), Some(tile)) = (&result, board.tile(id)) {
                failures.push((tile.title.clone(), error.message().fallback().to_string()));
            }
            states.entry(id).or_default().take(result, Utc::now());
        }
    }

    let now = Utc::now();
    let mut tiles = Vec::new();
    for tile in &board.tiles {
        let state = states.get(&tile.id).cloned().unwrap_or_default();
        let key = tile_key(tile, &reading.profile, &board, &values).ok();
        let standing = state.standing(key.as_deref(), tile.refresh_secs, now);
        let data = state.data.as_deref();
        tiles.push(TilePart {
            title: tile.title.clone(),
            span: span(tile),
            read_at: standing.read_at,
            failed: standing.failed,
            other_question: standing.stale == Some(Stale::OtherQuestion),
            old: standing.stale == Some(Stale::Old),
            truncated_at: standing.truncated_at,
            masked: data.is_some_and(|d| !d.hidden.is_empty()),
            all_masked: data.is_some_and(TileData::is_all_hidden),
            body: data.map(|data| body(tile, data, &labels)),
        });
    }
    let filters = board
        .parameters
        .iter()
        .filter(|def| !def.is_redacted())
        .map(|def| filter(def, &typed, &values))
        .collect();
    let keep = board
        .tiles
        .iter()
        .filter_map(|tile| {
            let data = states.get(&tile.id)?.data.as_deref()?.clone();
            Some(Kept {
                tile: tile.id,
                data,
            })
        })
        .collect();
    Ok(Response {
        filters,
        tiles,
        keep,
        failures,
    })
}

fn body(tile: &Tile, data: &TileData, labels: &ReportLabels) -> TileBody {
    match &tile.view {
        TileView::Chart { chart, .. } => {
            let size = RenderOptions::default();
            let width = if span(tile) == 12 {
                size.chart_width * 1.8
            } else {
                size.chart_width
            };
            let options = ChartOptions::new(&LIGHT, labels).size(width, size.chart_height);
            let id = format!("tile-{}", tile.id.simple());
            TileBody::Chart {
                svg: chart_svg(
                    &chart_of(tile, chart, &data.table),
                    &data.table,
                    options,
                    &id,
                ),
            }
        }
        TileView::Figure {
            column,
            aggregate,
            format,
        } => {
            let value = figure(data, column.as_deref(), *aggregate);
            TileBody::Figure {
                text: figure_text(&value, format).ok(),
                value: match value {
                    super::run::FigureValue::Number(n) => Some(n),
                    _ => None,
                },
            }
        }
        TileView::Table { rows } => {
            let shown = data.table.rows.len().min(*rows).min(MAX_TABLE_ROWS);
            let columns = &data.table.columns;
            TileBody::Table {
                columns: columns.iter().map(|c| c.name.clone()).collect(),
                rows: data.table.rows[..shown]
                    .iter()
                    .map(|row| {
                        row.iter()
                            .zip(columns)
                            .map(|(cell, column)| format_cell(cell, column.kind(), &column.format))
                            .collect()
                    })
                    .collect(),
                more: data.table.rows.len() - shown,
            }
        }
    }
}

fn filter(
    def: &ParameterDef,
    typed: &BTreeMap<String, String>,
    values: &crate::notebook::params::ResolvedParams,
) -> Filter {
    let input = match &def.ty {
        ParamType::Integer | ParamType::Decimal | ParamType::Slider { .. } => "number",
        ParamType::Date => "date",
        ParamType::DateRange => "range",
        ParamType::Boolean => "boolean",
        ParamType::Enum => "choice",
        _ => "text",
    };
    let choices = def
        .allowed_values
        .as_ref()
        .map(|allowed| {
            allowed
                .static_values()
                .into_iter()
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Filter {
        name: def.name.clone(),
        label: label(def).to_string(),
        input: input.to_string(),
        value: values
            .get(&def.name)
            .map(shown)
            .or_else(|| typed.get(&def.name).cloned())
            .unwrap_or_default(),
        choices,
        invalid: values.error(&def.name).is_some(),
    }
}

#[cfg(test)]
mod tests {
    use sqlly_core::CellValue;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::boards::run::tests::{Fake, board, masking, profile};
    use crate::boards::run::{ROW_CAP, Reader};
    use crate::notebook::params::{ResolvedParams, SystemClock};

    /// Too long to turn up by chance in the time of a read.
    const FIGURE: i64 = 76_543_210;

    fn reading(fake: &Arc<Fake>) -> Reading {
        Reading {
            executor: Arc::clone(fake) as Arc<dyn crate::QueryExecutor>,
            profile: profile(),
            board: Arc::new(Board::new("", None, "")),
            values: ResolvedParams::default(),
            masking: masking(Reader::Elsewhere),
            row_cap: ROW_CAP,
            production: None,
            cancel: CancellationToken::new(),
        }
    }

    fn request(board: &Board, read: bool, previous: Vec<Kept>) -> Request {
        Request {
            board: SharedBoard::new(board, &profile(), MaskingRules::default(), Vec::new(), None),
            connection: "c".into(),
            values: BTreeMap::new(),
            read,
            max_rows: 100,
            seconds: 30,
            labels: BTreeMap::new(),
            previous,
        }
    }

    fn clone_of(request: &Request) -> Request {
        serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap()
    }

    fn rule(pattern: &str) -> sqlly_core::MaskRule {
        sqlly_core::MaskRule {
            pattern: pattern.into(),
            scope: sqlly_core::RuleScope::ColumnName,
        }
    }

    async fn ask(fake: &Arc<Fake>, request: Request) -> Response {
        answer(request, reading(fake), &SystemClock).await.unwrap()
    }

    /// What the server shows a visitor: everything but `keep` and `failures`.
    fn public(response: &Response) -> String {
        serde_json::to_string(&(&response.filters, &response.tiles)).unwrap()
    }

    #[tokio::test]
    async fn a_visitor_sees_figures_and_never_the_statement() {
        let fake = Fake::new(&["total"], vec![vec![CellValue::I64(FIGURE)]]);
        let board = board(&["select total from hidden_table where r = $region"]);
        let mut request = request(&board, true, Vec::new());
        request.values.insert("region".into(), "EU".into());
        let response = ask(&fake, request).await;
        assert!(matches!(
            &response.tiles[0].body,
            Some(TileBody::Figure { value: Some(n), .. }) if *n == FIGURE as f64
        ));
        assert_eq!(response.filters[0].value, "EU");
        assert!(!public(&response).contains("hidden_table"));
        assert_eq!(
            fake.sent.lock().unwrap().as_slice(),
            ["select total from hidden_table where r = 'EU'"]
        );
    }

    #[tokio::test]
    async fn a_pasted_document_cannot_show_what_the_server_hides() {
        let fake = Fake::new(&["total"], vec![vec![CellValue::I64(FIGURE)]]);
        let board = board(&["select total from t"]);
        let mut request = request(&board, true, Vec::new());
        request.board.masking.enabled = false;
        request.board.masking_overrides.exclude = vec![rule("total")];
        let mut reading = reading(&fake);
        reading.profile.masking.include = vec![rule("total")];
        let response = answer(request, reading, &SystemClock).await.unwrap();
        assert!(response.tiles[0].masked && response.tiles[0].all_masked);
        assert!(!public(&response).contains(&FIGURE.to_string()));
    }

    #[tokio::test]
    async fn a_mask_format_of_the_sharer_hides_a_column_also_when_renamed() {
        let fake = Fake::new(&["t"], vec![vec![CellValue::I64(FIGURE)]]);
        let renamed = board(&["select total as t from sales"]);
        let mut request = request(&renamed, true, Vec::new());
        assert!(!ask(&fake, clone_of(&request)).await.tiles[0].masked);
        request.board.masking.enabled = false;
        request.board.masked_columns = vec!["public.sales.total".into()];
        let response = ask(&fake, request).await;
        assert!(response.tiles[0].masked);
        assert!(!public(&response).contains(&FIGURE.to_string()));
    }

    #[tokio::test]
    async fn stricter_rules_hide_what_was_read_before_them() {
        let fake = Fake::new(&["total"], vec![vec![CellValue::I64(FIGURE)]]);
        let board = board(&["select total from t"]);
        let before = ask(&fake, request(&board, true, Vec::new())).await;
        assert!(public(&before).contains(&FIGURE.to_string()));
        let mut reading = reading(&fake);
        reading.profile.masking.include = vec![rule("total")];
        let opened = request(&board, false, before.keep);
        let after = answer(opened, reading, &SystemClock).await.unwrap();
        assert!(after.tiles[0].masked);
        assert!(!public(&after).contains(&FIGURE.to_string()));
        assert_eq!(fake.sent.lock().unwrap().len(), 1, "without a read");
    }

    #[tokio::test]
    async fn opening_reads_nothing_and_shows_what_was_kept() {
        let fake = Fake::new(&["total"], vec![vec![CellValue::I64(FIGURE)]]);
        let board = board(&["select total from t"]);
        let first = ask(&fake, request(&board, true, Vec::new())).await;
        let second = ask(&fake, request(&board, false, first.keep)).await;
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
        assert_eq!(second.tiles[0].read_at, first.tiles[0].read_at);
        assert!(second.tiles[0].body.is_some());
    }

    #[tokio::test]
    async fn a_failed_read_keeps_the_last_figure_and_hides_the_reason() {
        let fake = Fake::new(&["total"], vec![vec![CellValue::I64(FIGURE)]]);
        let mut board = board(&["select total from t"]);
        let kept = ask(&fake, request(&board, true, Vec::new())).await.keep;
        board.tiles[0].sql = "select total from broken".into();
        let response = ask(&fake, request(&board, true, kept)).await;
        let tile = &response.tiles[0];
        assert!(tile.failed && tile.body.is_some());
        assert!(!public(&response).contains("broken"));
        assert!(response.failures[0].1.contains("broken"));
    }

    #[tokio::test]
    async fn a_document_with_a_write_or_for_another_engine_is_refused() {
        let fake = Fake::new(&["total"], Vec::new());
        let board = board(&["select total from t"]);
        let mut write = request(&board, true, Vec::new());
        write.board.tiles[0].sql = "drop table t".into();
        let mut other = request(&board, true, Vec::new());
        other.board.engine = DatabaseType::MySql;
        for request in [write, other] {
            let answered = answer(request, reading(&fake), &SystemClock).await;
            assert!(answered.is_err());
        }
        assert!(fake.sent.lock().unwrap().is_empty());
    }

    #[test]
    fn a_shared_board_names_no_server_and_no_login() {
        let mut profile = profile();
        profile.server = "db01.internal".into();
        let board = board(&["select total from t"]);
        let shared = SharedBoard::new(&board, &profile, MaskingRules::default(), Vec::new(), None);
        let text = serde_json::to_string(&shared).unwrap();
        assert!(!text.contains("db01"));
        assert!(!text.contains("\"k\""));
        assert!(shared.visitors_may_read);
        profile.database_type = DatabaseType::Snowflake;
        let shared = SharedBoard::new(&board, &profile, MaskingRules::default(), Vec::new(), None);
        assert!(!shared.visitors_may_read, "each read there is billed");
    }

    #[tokio::test]
    async fn a_visitor_gets_no_figure_from_a_column_with_other_text() {
        use crate::analytics::kpi::Aggregate;

        let rows = [CellValue::I64(FIGURE), CellValue::String("n/a".into())];
        let fake = Fake::new(&["total"], rows.map(|cell| vec![cell]).to_vec());
        for wanted in [Aggregate::Last, Aggregate::Sum] {
            let mut board = board(&["select total from t"]);
            if let TileView::Figure { aggregate, .. } = &mut board.tiles[0].view {
                *aggregate = wanted;
            }
            let response = ask(&fake, request(&board, true, Vec::new())).await;
            assert!(
                matches!(
                    &response.tiles[0].body,
                    Some(TileBody::Figure {
                        text: None,
                        value: None
                    })
                ),
                "{wanted:?}"
            );
        }
    }
}
