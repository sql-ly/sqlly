//! Turns the v2 frame pieces ([`super::frames`]) into result events: primary
//! tables and their rows, warnings, visualization requests, the resource
//! consumption payload, inline errors and the data set's completion. Pure
//! and synchronous, so the streaming executor and the materialized helpers
//! share it and the tests feed it recorded responses.

use serde_json::Value;
use sqlly_core::{CellValue, ResultVisualization};

use super::format::{
    KustoColumn, one_api_errors_text, parse_completion_information, parse_table_header,
    parse_visualizations, row_cells,
};
use super::frames::FramePiece;

/// Most bytes of side-table rows (`QueryProperties`,
/// `QueryCompletionInformation`) held while their table streams. They are a
/// handful of small rows in practice; the bound only stops a response that
/// is not what it claims from filling memory.
pub const MAX_SIDE_TABLE_BYTES: usize = 64 * 1024 * 1024;

/// Why a response could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// Not the JSON the v2 protocol promises; the text says what was wrong.
    Malformed(String),
    /// The cluster sent progressive frames (`TableHeader`, `TableFragment`,
    /// `TableProgress`, `TableCompletion`). SQLLY asks for non-progressive
    /// results and does not assemble fragments, so it says so instead of
    /// showing an empty result.
    Progressive,
    /// Buffered rows passed this many bytes.
    TooLarge(usize),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Malformed(text) => f.write_str(text),
            DecodeError::Progressive => f.write_str(
                "the cluster sent progressive results, which SQLLY does not read; remove `set results_progressive_enabled` from the query",
            ),
            DecodeError::TooLarge(limit) => write!(
                f,
                "the cluster's reply is larger than SQLLY reads in one piece ({limit} bytes)"
            ),
        }
    }
}

impl std::error::Error for DecodeError {}

fn is_progressive_frame(frame: &Value) -> bool {
    matches!(
        frame.get("FrameType").and_then(Value::as_str),
        Some("TableHeader" | "TableFragment" | "TableProgress" | "TableCompletion")
    )
}

/// One decoded event, in response order.
#[derive(Debug, Clone, PartialEq)]
pub enum Decoded {
    /// A primary result table starts.
    BeginPrimary {
        table_id: i64,
        name: String,
        columns: Vec<KustoColumn>,
    },
    /// One row of the current primary table.
    Row(Vec<CellValue>),
    /// A warning or error event from `QueryCompletionInformation`.
    Warning(String),
    /// A `render` request for the primary table with this id.
    Visualization {
        table_id: i64,
        visualization: ResultVisualization,
    },
    /// The `QueryResourceConsumption` payload (raw JSON text).
    ResourceConsumption(String),
    /// An error the service wrote inside a table (a partial failure after
    /// some rows).
    InlineError(String),
    /// `DataSetCompletion`.
    Completion {
        has_errors: bool,
        cancelled: bool,
        error: Option<String>,
    },
}

enum Current {
    None,
    Primary(Vec<KustoColumn>),
    Side {
        kind: String,
        columns: Vec<KustoColumn>,
        rows: Vec<Value>,
        /// Bytes of row text buffered so far.
        bytes: usize,
    },
}

/// Stateful decoder over [`FramePiece`]s.
pub struct V2Decoder {
    current: Current,
    completed: bool,
}

impl Default for V2Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl V2Decoder {
    pub fn new() -> Self {
        Self {
            current: Current::None,
            completed: false,
        }
    }

    /// True once `DataSetCompletion` was seen.
    pub fn completed(&self) -> bool {
        self.completed
    }

    /// Decode one piece. Malformed JSON is an error: the response cannot be
    /// trusted past it.
    pub fn decode(&mut self, piece: FramePiece) -> Result<Vec<Decoded>, DecodeError> {
        let parse = |bytes: &[u8]| {
            serde_json::from_slice::<Value>(bytes).map_err(|e| {
                DecodeError::Malformed(format!(
                    "the cluster sent a response SQLLY could not read: {e}"
                ))
            })
        };
        match piece {
            FramePiece::Frame(bytes) => {
                let frame = parse(&bytes)?;
                if is_progressive_frame(&frame) {
                    return Err(DecodeError::Progressive);
                }
                Ok(self.whole_frame(&frame))
            }
            FramePiece::TableStart(bytes) => {
                let frame = parse(&bytes)?;
                // A `TableFragment` carries `Rows` too, so it arrives here.
                if is_progressive_frame(&frame) {
                    return Err(DecodeError::Progressive);
                }
                let header = parse_table_header(&frame);
                if header.kind == "PrimaryResult" {
                    self.current = Current::Primary(header.columns.clone());
                    Ok(vec![Decoded::BeginPrimary {
                        table_id: header.table_id,
                        name: header.name,
                        columns: header.columns,
                    }])
                } else {
                    self.current = Current::Side {
                        kind: header.kind,
                        columns: header.columns,
                        rows: Vec::new(),
                        bytes: 0,
                    };
                    Ok(Vec::new())
                }
            }
            FramePiece::Row(bytes) => {
                let row_bytes = bytes.len();
                let row = parse(&bytes)?;
                if let Value::Object(_) = &row {
                    let text = one_api_errors_text(&row)
                        .unwrap_or_else(|| format!("the cluster reported an error: {row}"));
                    return Ok(vec![Decoded::InlineError(text)]);
                }
                match &mut self.current {
                    Current::Primary(columns) => {
                        let cells = row.as_array().map(Vec::as_slice).unwrap_or(&[]);
                        Ok(vec![Decoded::Row(row_cells(columns, cells))])
                    }
                    Current::Side { rows, bytes, .. } => {
                        *bytes += row_bytes;
                        if *bytes > MAX_SIDE_TABLE_BYTES {
                            return Err(DecodeError::TooLarge(MAX_SIDE_TABLE_BYTES));
                        }
                        rows.push(row);
                        Ok(Vec::new())
                    }
                    Current::None => Ok(Vec::new()),
                }
            }
            FramePiece::TableEnd => {
                let current = std::mem::replace(&mut self.current, Current::None);
                Ok(match current {
                    Current::Side {
                        kind,
                        columns,
                        rows,
                        ..
                    } => side_table(&kind, &columns, &rows),
                    _ => Vec::new(),
                })
            }
        }
    }

    fn whole_frame(&mut self, frame: &Value) -> Vec<Decoded> {
        match frame.get("FrameType").and_then(Value::as_str) {
            Some("DataSetCompletion") => {
                self.completed = true;
                vec![Decoded::Completion {
                    has_errors: frame
                        .get("HasErrors")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    cancelled: frame
                        .get("Cancelled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    error: frame.get("OneApiErrors").and_then(one_api_errors_text),
                }]
            }
            // A table frame written without a `Rows` member: an empty table.
            Some("DataTable") => {
                let header = parse_table_header(frame);
                if header.kind == "PrimaryResult" {
                    vec![Decoded::BeginPrimary {
                        table_id: header.table_id,
                        name: header.name,
                        columns: header.columns,
                    }]
                } else {
                    side_table(&header.kind, &header.columns, &[])
                }
            }
            // DataSetHeader and anything unknown. Progressive frames never
            // reach here: `decode` refuses them.
            _ => Vec::new(),
        }
    }
}

fn side_table(kind: &str, columns: &[KustoColumn], rows: &[Value]) -> Vec<Decoded> {
    match kind {
        "QueryProperties" => parse_visualizations(columns, rows)
            .into_iter()
            .map(|(table_id, visualization)| Decoded::Visualization {
                table_id,
                visualization,
            })
            .collect(),
        "QueryCompletionInformation" => {
            let info = parse_completion_information(columns, rows);
            let mut out: Vec<Decoded> = info.warnings.into_iter().map(Decoded::Warning).collect();
            if let Some(raw) = info.resource_consumption {
                out.push(Decoded::ResourceConsumption(raw));
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Decode a whole buffered v2 body (tests and small reads).
pub fn decode_all(body: &[u8]) -> Result<Vec<Decoded>, DecodeError> {
    let mut reader = super::frames::FrameReader::new();
    let mut decoder = V2Decoder::new();
    let mut out = Vec::new();
    for piece in reader.push(body) {
        out.extend(decoder.decode(piece)?);
    }
    if let Some(limit) = reader.overflowed() {
        return Err(DecodeError::TooLarge(limit));
    }
    if !reader.is_done() {
        return Err(DecodeError::Malformed(
            "the cluster's response ended before it was complete".to_string(),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Regression: progressive frames were dropped without a word, so a
    // query that turned them on showed a successful run with no result.
    #[test]
    fn progressive_frames_are_refused_not_dropped() {
        let fragment = br#"[{"FrameType":"DataSetHeader","IsProgressive":true,"Version":"v2.0"},
            {"FrameType":"TableHeader","TableId":1,"TableKind":"PrimaryResult","TableName":"PrimaryResult","Columns":[{"ColumnName":"x","ColumnType":"long"}]},
            {"FrameType":"TableFragment","TableId":1,"FieldCount":1,"TableFragmentType":"DataAppend","Rows":[[1]]},
            {"FrameType":"TableCompletion","TableId":1,"RowCount":1},
            {"FrameType":"DataSetCompletion","HasErrors":false,"Cancelled":false}]"#;
        assert_eq!(decode_all(fragment), Err(DecodeError::Progressive));
        let fragment_only = br#"[{"FrameType":"TableFragment","TableId":1,"Rows":[[1]]}]"#;
        assert_eq!(decode_all(fragment_only), Err(DecodeError::Progressive));
    }

    #[test]
    fn side_table_rows_are_bounded() {
        let mut decoder = V2Decoder::new();
        decoder
            .decode(FramePiece::TableStart(
                br#"{"FrameType":"DataTable","TableId":0,"TableKind":"QueryProperties","TableName":"@ExtendedProperties","Columns":[]}"#.to_vec(),
            ))
            .unwrap();
        let Current::Side { bytes, .. } = &mut decoder.current else {
            panic!("a side table is open");
        };
        *bytes = MAX_SIDE_TABLE_BYTES;
        assert_eq!(
            decoder.decode(FramePiece::Row(b"[1]".to_vec())),
            Err(DecodeError::TooLarge(MAX_SIDE_TABLE_BYTES))
        );
    }
}
