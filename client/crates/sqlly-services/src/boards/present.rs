//! Read tiles as something to keep or send: a report document, and a digest
//! with its figures in the message.
//!
//! Nothing here holds a statement, a server name or a database's own error
//! text: what leaves through a report or a digest says only that a tile
//! failed.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlly_core::DisplayMessage;
use uuid::Uuid;

use super::params::shown;
use super::run::{FigureValue, Stale, Standing, TileData, TileState, figure};
use super::{Board, DigestFormat, Tile, TileView};
use crate::delivery::{Attachment, Message};
use crate::notebook::params::ResolvedParams;
use crate::report::chart::{ChartKind, ChartSpec, Encoding};
use crate::report::doc::{
    Block, ChartBlock, Column, Columns, Heading, KpiBlock, MarkdownBlock, ReportLayout, ReportMeta,
    ReportParameter, TableBlock, TableColumn,
};
use crate::report::format::{ValueFormat, format_number};
use crate::report::{RenderOptions, ReportDoc, ReportError, ReportFormat, md, render};

/// Turns a message into the reader's language.
pub type Say = fn(&DisplayMessage) -> String;

/// A board and what its tiles hold now.
pub struct Snapshot<'a> {
    pub board: &'a Board,
    pub states: &'a HashMap<Uuid, TileState>,
    /// What each tile asks now ([`super::run::tile_key`]).
    pub keys: &'a HashMap<Uuid, String>,
    pub values: &'a ResolvedParams,
    pub now: DateTime<Utc>,
}

impl Snapshot<'_> {
    fn standing(&self, tile: &Tile) -> Standing {
        self.states
            .get(&tile.id)
            .map(|state| {
                state.standing(
                    self.keys.get(&tile.id).map(String::as_str),
                    tile.refresh_secs,
                    self.now,
                )
            })
            .unwrap_or_default()
    }

    fn data(&self, tile: &Tile) -> Option<&TileData> {
        self.states.get(&tile.id)?.data.as_deref()
    }

    /// Tiles whose last read failed.
    #[must_use]
    pub fn failed(&self) -> usize {
        self.board
            .tiles
            .iter()
            .filter(|t| self.standing(t).failed)
            .count()
    }
}

/// A moment, the same for every reader.
#[must_use]
pub fn stamp(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

/// Everything a tile has to say about its data, the most important first.
#[must_use]
pub fn notes(standing: Standing, data: Option<&TileData>) -> Vec<DisplayMessage> {
    let mut notes = Vec::new();
    match (standing.failed, standing.read_at) {
        (true, Some(_)) => notes.push(DisplayMessage::new(
            "workbench.boards.note_failed_kept",
            "The last read failed. This is the earlier result.",
        )),
        (true, None) => notes.push(DisplayMessage::new(
            "workbench.boards.note_failed",
            "This tile could not be read.",
        )),
        (false, None) => notes.push(DisplayMessage::new(
            "workbench.boards.note_never_read",
            "Not read yet.",
        )),
        (false, Some(_)) => {}
    }
    match standing.stale {
        Some(Stale::OtherQuestion) => notes.push(DisplayMessage::new(
            "workbench.boards.note_other_filters",
            "This answers an earlier filter or query.",
        )),
        Some(Stale::Old) => notes.push(DisplayMessage::new(
            "workbench.boards.note_old",
            "This may be out of date.",
        )),
        None => {}
    }
    if let Some(rows) = standing.truncated_at {
        notes.push(
            DisplayMessage::new(
                "workbench.boards.note_truncated",
                format!("Only the first {rows} rows were read, so this is not the whole answer."),
            )
            .with_arg("rows", rows.to_string()),
        );
    }
    if data.is_some_and(TileData::is_all_hidden) {
        notes.push(DisplayMessage::new(
            "workbench.boards.note_all_masked",
            "Hidden because masking is on.",
        ));
    } else if data.is_some_and(|d| !d.hidden.is_empty()) {
        notes.push(DisplayMessage::new(
            "workbench.boards.note_masked",
            "Some values are masked.",
        ));
    }
    if let Some(at) = standing.read_at {
        let time = stamp(at);
        notes.push(
            DisplayMessage::new("workbench.boards.note_read_at", format!("Read {time}"))
                .with_arg("time", time),
        );
    }
    notes
}

fn note_line(standing: Standing, data: Option<&TileData>, say: Say) -> String {
    notes(standing, data)
        .iter()
        .map(say)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A figure as text; words when there is no number to show.
pub fn figure_text(value: &FigureValue, format: &ValueFormat) -> Result<String, DisplayMessage> {
    match value {
        FigureValue::Number(n) => Ok(format_number(*n, format)),
        FigureValue::Masked => Err(DisplayMessage::new(
            "workbench.boards.figure_masked",
            "Masked",
        )),
        FigureValue::Nothing => Err(DisplayMessage::new(
            "workbench.boards.figure_nothing",
            "No value",
        )),
        FigureValue::NoColumn(column) => Err(DisplayMessage::new(
            "workbench.boards.figure_no_column",
            format!("The result has no column {column}"),
        )
        .with_arg("column", column)),
    }
}

/// Series a chart takes from a result when it names none itself.
const AUTO_SERIES: usize = 8;

/// The chart of a tile: with the tile's name when it has no title, and with
/// columns of `table` for what it leaves open. The results grid saves "pick
/// for me" as no column at all, which only the data can answer.
#[must_use]
pub fn chart_of(tile: &Tile, chart: &ChartSpec, table: &TableBlock) -> ChartSpec {
    let mut chart = chart.clone();
    if chart.title.as_deref().is_none_or(|t| t.trim().is_empty()) {
        chart.title = Some(tile.title.clone());
    }
    let numeric = |c: &&TableColumn| c.kind().is_numeric();
    if chart.x.is_none() && chart.kind != ChartKind::Histogram {
        chart.x = table
            .columns
            .iter()
            .find(|c| !numeric(c))
            .or_else(|| table.columns.first())
            .map(|c| Encoding::new(c.name.clone()));
    }
    if chart.y.is_empty() {
        let x = chart.x.as_ref().map(|x| x.column.clone());
        let most = match chart.kind {
            ChartKind::Bar | ChartKind::Line | ChartKind::Area => AUTO_SERIES,
            _ => 1,
        };
        chart.y = table
            .columns
            .iter()
            .filter(numeric)
            .filter(|c| Some(&c.name) != x.as_ref())
            .take(most)
            .map(|c| Encoding::new(c.name.clone()))
            .collect();
    }
    chart
}

fn heading(text: &str) -> Block {
    Block::Heading(Heading {
        level: 3,
        text: text.to_string(),
    })
}

fn note_block(text: String) -> Block {
    Block::Markdown(MarkdownBlock {
        source: md::escape(&text),
    })
}

fn tile_blocks(snapshot: &Snapshot<'_>, tile: &Tile, say: Say) -> Vec<Block> {
    let data = snapshot.data(tile);
    let notes = note_line(snapshot.standing(tile), data, say);
    let Some(data) = data else {
        return vec![heading(&tile.title), note_block(notes)];
    };
    match &tile.view {
        TileView::Chart { chart, .. } => vec![Block::Chart(ChartBlock {
            spec: chart_of(tile, chart, &data.table),
            data: data.table.clone(),
            caption: Some(notes),
            ..Default::default()
        })],
        TileView::Figure {
            column,
            aggregate,
            format,
        } => {
            let value = figure(data, column.as_deref(), *aggregate);
            let caption = match figure_text(&value, format) {
                Ok(_) => notes,
                Err(words) => format!("{}. {notes}", say(&words)),
            };
            vec![Block::Kpi(KpiBlock {
                label: tile.title.clone(),
                value: match value {
                    FigureValue::Number(n) => Some(n),
                    _ => None,
                },
                format: format.clone(),
                caption: Some(caption),
                ..Default::default()
            })]
        }
        TileView::Table { rows } => {
            let mut table = data.table.clone();
            table.title = Some(tile.title.clone());
            table.caption = Some(notes);
            table.max_rows = Some(*rows);
            vec![Block::Table(table)]
        }
    }
}

/// Columns of a 12-column row a tile takes.
#[must_use]
pub fn span(tile: &Tile) -> u8 {
    match (&tile.view, tile.wide) {
        (_, true) | (TileView::Table { .. }, false) => 12,
        (TileView::Figure { .. }, false) => 4,
        (TileView::Chart { .. }, false) => 6,
    }
}

/// The board as a report, in rows of tiles.
#[must_use]
pub fn report(snapshot: &Snapshot<'_>, say: Say) -> ReportDoc {
    let mut blocks = Vec::new();
    let mut row: Vec<Column> = Vec::new();
    let mut used = 0;
    for tile in &snapshot.board.tiles {
        let span = span(tile);
        if used + span > 12 {
            blocks.push(Block::Columns(Columns {
                columns: std::mem::take(&mut row),
            }));
            used = 0;
        }
        used += span;
        row.push(Column {
            span,
            blocks: tile_blocks(snapshot, tile, say),
        });
    }
    if !row.is_empty() {
        blocks.push(Block::Columns(Columns { columns: row }));
    }
    let parameters = snapshot
        .board
        .parameters
        .iter()
        .filter_map(|def| {
            Some(ReportParameter {
                name: label(def).to_string(),
                value: shown(snapshot.values.get(&def.name)?),
                sensitive: def.is_redacted(),
            })
        })
        .collect();
    ReportDoc {
        meta: ReportMeta {
            title: snapshot.board.name.clone(),
            generated_at: Some(
                snapshot
                    .now
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ),
            parameters,
            layout: ReportLayout {
                cover: false,
                contents: false,
                ..ReportLayout::default()
            },
            ..ReportMeta::default()
        },
        blocks,
    }
}

/// The name a filter is shown under.
#[must_use]
pub fn label(def: &crate::notebook::params::ParameterDef) -> &str {
    if def.label.trim().is_empty() {
        &def.name
    } else {
        &def.label
    }
}

/// The digest: every figure and every warning in the text, and the board as a
/// PDF or its charts as images beside it.
pub fn digest(
    snapshot: &Snapshot<'_>,
    format: DigestFormat,
    options: &RenderOptions,
) -> Result<Message, ReportError> {
    let say = options.resolve_message;
    let mut text = String::new();
    for def in &snapshot.board.parameters {
        if let Some(value) = snapshot
            .values
            .get(&def.name)
            .filter(|_| !def.is_redacted())
        {
            text.push_str(&format!(
                "{}: {}\n\n",
                md::escape(label(def)),
                md::escape(&shown(value))
            ));
        }
    }
    for tile in &snapshot.board.tiles {
        let data = snapshot.data(tile);
        let notes = md::escape(&note_line(snapshot.standing(tile), data, say));
        let title = md::escape(&tile.title);
        let value = match (&tile.view, data) {
            (
                TileView::Figure {
                    column,
                    aggregate,
                    format,
                },
                Some(data),
            ) => {
                let value = figure(data, column.as_deref(), *aggregate);
                figure_text(&value, format).unwrap_or_else(|words| say(&words))
            }
            (_, Some(data)) => {
                let rows = data.table.rows.len();
                say(
                    &DisplayMessage::new("workbench.boards.digest_rows", format!("{rows} rows"))
                        .with_arg("rows", rows.to_string()),
                )
            }
            (_, None) => {
                text.push_str(&format!("- **{title}**: {notes}\n"));
                continue;
            }
        };
        text.push_str(&format!("- **{title}**: {}. {notes}\n", md::escape(&value)));
    }
    let doc = report(snapshot, say);
    let format = match format {
        DigestFormat::Pdf => ReportFormat::Pdf,
        DigestFormat::Images => ReportFormat::Png,
    };
    let files = match render(&doc, format, options) {
        Ok(output) => output.files,
        // A board of figures and tables has no chart to draw.
        Err(ReportError::Empty(ReportFormat::Png)) => Vec::new(),
        Err(error) => return Err(error),
    };
    Ok(Message {
        title: snapshot.board.name.clone(),
        markdown: text,
        link: None,
        attachments: files
            .into_iter()
            .map(|file| Attachment {
                // Some formats name files in a folder of their own.
                file_name: file.path.rsplit('/').next().unwrap_or_default().to_string(),
                media_type: file.media_type.to_string(),
                bytes: file.bytes,
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use sqlly_core::{CellValue, DatabaseType, ResultColumn};

    use super::*;
    use crate::analytics::kpi::Aggregate;
    use crate::boards::run::TileError;
    use crate::notebook::cells::chart::table_block;
    use crate::notebook::output::Completeness;
    use crate::report::english;
    use crate::tool_read::ReadError;

    fn data(completeness: Completeness) -> TileData {
        let column = |name: &str, data_type: &str| ResultColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
        };
        TileData {
            table: table_block(
                &[column("region", "text"), column("total", "integer")],
                vec![
                    vec![CellValue::String("<b>EU</b>".into()), CellValue::I64(40)],
                    vec![CellValue::String("US".into()), CellValue::I64(2)],
                ],
                completeness,
                2,
            ),
            read_at: Utc::now(),
            key: "k".into(),
            hidden: Vec::new(),
            private: Vec::new(),
        }
    }

    #[test]
    fn a_tile_with_nothing_left_to_show_says_why() {
        let standing = TileState::default().standing(None, None, Utc::now());
        let said = |hidden: &[&str]| -> String {
            let mut data = data(Completeness::Complete);
            data.hidden = hidden.iter().map(|name| name.to_string()).collect();
            format!("{:?}", notes(standing, Some(&data)))
        };
        let (some, all) = ("boards.note_masked", "boards.note_all_masked");
        assert!(!said(&[]).contains(some) && !said(&[]).contains(all));
        assert!(said(&["total"]).contains(some) && !said(&["total"]).contains(all));
        let nothing = said(&["region", "total"]);
        assert!(nothing.contains(all) && !nothing.contains(some));
    }

    #[test]
    fn an_open_chart_takes_its_columns_from_the_data() {
        let engine = DatabaseType::Postgres;
        let open = ChartSpec::new(ChartKind::Bar);
        let view = TileView::Chart {
            chart: open.clone(),
            grid_directive: None,
        };
        let tile = Tile::new("Regions", "select 1", engine, view).unwrap();
        let table = data(Completeness::Complete).table;
        let chart = chart_of(&tile, &open, &table);
        assert_eq!(chart.title.as_deref(), Some("Regions"));
        assert_eq!(chart.x, Some(Encoding::new("region")));
        assert_eq!(chart.y, [Encoding::new("total")]);
        // What the person chose stays, even when it is gone from the data.
        let chosen = ChartSpec::new(ChartKind::Pie).x("old").y("older");
        let kept = chart_of(&tile, &chosen, &table);
        assert_eq!((kept.x, kept.y), (chosen.x, chosen.y));
    }

    struct Fixture {
        board: Board,
        states: HashMap<Uuid, TileState>,
        keys: HashMap<Uuid, String>,
        values: ResolvedParams,
    }

    /// A chart, a figure whose last read failed, and a tile never read.
    fn fixture() -> Fixture {
        let engine = DatabaseType::Postgres;
        let mut chart = ChartSpec::new(ChartKind::Bar);
        chart.x = Some(Encoding::new("region"));
        chart.y = vec![Encoding::new("total")];
        let sum = TileView::Figure {
            column: Some("total".into()),
            aggregate: Aggregate::Sum,
            format: ValueFormat::default(),
        };
        let mut board = Board::new("Sales_*now*", None, "secret-host");
        for (title, view) in [
            (
                "By region",
                TileView::Chart {
                    chart,
                    grid_directive: None,
                },
            ),
            ("Total", sum.clone()),
            ("Never", sum),
        ] {
            let sql = "select region, total from hidden_table";
            let tile = Tile::new(title, sql, engine, view).unwrap();
            board.pin(tile, engine).unwrap();
        }
        let mut states = HashMap::new();
        let mut chart = TileState::default();
        chart.take(Ok(data(Completeness::Truncated { cap: 2 })), Utc::now());
        states.insert(board.tiles[0].id, chart);
        let mut total = TileState::default();
        total.take(Ok(data(Completeness::Complete)), Utc::now());
        let error = ReadError::Failed("host db01.internal refused user app".into());
        total.take(Err(TileError::Read(error)), Utc::now());
        states.insert(board.tiles[1].id, total);
        let keys = board
            .tiles
            .iter()
            .map(|t| (t.id, "k".to_string()))
            .collect();
        Fixture {
            board,
            states,
            keys,
            values: ResolvedParams::default(),
        }
    }

    impl Fixture {
        fn snapshot(&self) -> Snapshot<'_> {
            Snapshot {
                board: &self.board,
                states: &self.states,
                keys: &self.keys,
                values: &self.values,
                now: Utc::now(),
            }
        }
    }

    #[test]
    fn a_digest_gives_figures_and_says_what_is_wrong_with_them() {
        let fixture = fixture();
        let options = RenderOptions::default();
        let message = digest(&fixture.snapshot(), DigestFormat::Images, &options).unwrap();
        let line = |title: &str| {
            message
                .markdown
                .lines()
                .find(|l| l.contains(title))
                .unwrap()
                .to_string()
        };
        assert!(line("Total").contains("42"));
        assert!(line("Total").contains("The last read failed"));
        assert!(line("By region").contains("first 2 rows"));
        assert!(line("Never").contains("Not read yet"));
        assert_eq!(fixture.snapshot().failed(), 1);
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].media_type, "image/png");
        assert!(!message.attachments[0].file_name.contains('/'));
    }

    #[test]
    fn nothing_that_leaves_names_the_statement_the_server_or_its_error() {
        let fixture = fixture();
        let options = RenderOptions::default();
        let doc = report(&fixture.snapshot(), english);
        let html = render(&doc, ReportFormat::Html, &options).unwrap();
        let html = String::from_utf8(html.files[0].bytes.clone()).unwrap();
        let digest = digest(&fixture.snapshot(), DigestFormat::Images, &options).unwrap();
        for text in [&html, &digest.markdown] {
            for secret in ["hidden_table", "db01", "secret-host", "select region"] {
                assert!(!text.contains(secret), "{secret}");
            }
        }
        assert!(!html.contains("<b>EU</b>"));
    }

    #[test]
    fn rows_never_pass_twelve_columns() {
        let fixture = fixture();
        let doc = report(&fixture.snapshot(), english);
        for block in &doc.blocks {
            let Block::Columns(row) = block else {
                panic!("tiles stand in rows");
            };
            assert!(row.columns.iter().map(|c| c.span).sum::<u8>() <= 12);
        }
        assert_eq!(doc.blocks.len(), 2);
    }

    /// A board with the last value and the sum of a column that holds `cells`.
    fn last_and_sum(cells: &[CellValue]) -> Fixture {
        let engine = DatabaseType::Postgres;
        let mut board = Board::new("Figures", None, "c");
        let (mut states, mut keys) = (HashMap::new(), HashMap::new());
        for (title, aggregate) in [("Newest", Aggregate::Last), ("Whole", Aggregate::Sum)] {
            let view = TileView::Figure {
                column: Some("total".into()),
                aggregate,
                format: ValueFormat::default(),
            };
            let tile = Tile::new(title, "select total from t", engine, view).unwrap();
            let mut data = data(Completeness::Complete);
            data.table = table_block(
                &[ResultColumn {
                    name: "total".into(),
                    data_type: "numeric".into(),
                    nullable: true,
                }],
                cells.iter().map(|cell| vec![cell.clone()]).collect(),
                Completeness::Complete,
                cells.len() as u64,
            );
            let mut state = TileState::default();
            state.take(Ok(data), Utc::now());
            states.insert(tile.id, state);
            keys.insert(tile.id, "k".to_string());
            board.pin(tile, engine).unwrap();
        }
        Fixture {
            board,
            states,
            keys,
            values: ResolvedParams::default(),
        }
    }

    #[test]
    fn exports_and_digests_say_no_value_instead_of_another_rows_number() {
        let fixture = last_and_sum(&[CellValue::I64(777), CellValue::String("1,234.50".into())]);
        let options = RenderOptions::default();
        let doc = report(&fixture.snapshot(), english);

        let html = render(&doc, ReportFormat::Html, &options).unwrap();
        let html = String::from_utf8(html.files[0].bytes.clone()).unwrap();
        assert!(!html.contains(">777<"), "html");
        assert_eq!(html.matches("No value").count(), 2, "html");

        let pdf = render(&doc, ReportFormat::Pdf, &options).unwrap();
        let pdf = lopdf::Document::load_mem(&pdf.files[0].bytes).unwrap();
        let pages: Vec<u32> = pdf.get_pages().keys().copied().collect();
        let text = pdf.extract_text(&pages).unwrap();
        assert!(!text.contains("777"), "{text}");
        assert_eq!(text.matches("No value").count(), 2, "{text}");

        let digest = digest(&fixture.snapshot(), DigestFormat::Images, &options).unwrap();
        assert!(!digest.markdown.contains("777"), "{}", digest.markdown);
        assert_eq!(digest.markdown.matches("No value").count(), 2);
    }
}
