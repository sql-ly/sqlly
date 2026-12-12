//! Incremental reader for the Kusto v2 response: a JSON array of frames
//! (`DataSetHeader`, `DataTable`…, `DataSetCompletion`) whose primary result
//! tables can hold millions of rows. The reader never holds a whole table:
//! it hands out each frame that is not a table whole, and for a `DataTable`
//! its header (everything before `Rows`) and then one row at a time, so the
//! driver can stream rows into the grid as the body arrives.
//!
//! It is a byte scanner over the JSON structure only (depth, strings,
//! escapes); every piece it emits is parsed with `serde_json` by the caller.
//! It relies on one property of the service's output: a `DataTable` frame
//! writes `Columns` before `Rows` (the documented frame layout), so the
//! header handed out ahead of the rows always carries the columns.

/// Most bytes one buffered piece may reach: a non-table frame, a table
/// header, or a single row. Kusto caps a `dynamic` cell at a few megabytes
/// and a whole result set at 64 MB by default, so a real row is far below
/// this; the bound stops a response that never closes a row or a frame from
/// growing without limit.
pub const MAX_PIECE_BYTES: usize = 256 * 1024 * 1024;

/// One piece of the response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FramePiece {
    /// A complete non-table frame (or a table frame without a `Rows` key).
    Frame(Vec<u8>),
    /// A `DataTable` frame's members before `Rows`, closed into a JSON
    /// object.
    TableStart(Vec<u8>),
    /// One element of the current table's `Rows` array: an array of cells,
    /// or an object carrying an inline error.
    Row(Vec<u8>),
    /// The current table frame ended.
    TableEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Before the opening `[`.
    Start,
    /// Between frames at the top level.
    Between,
    /// Inside a frame, before its `Rows`.
    Header,
    /// Inside the `Rows` array, between rows.
    Rows,
    /// Inside one row.
    Row,
    /// After the `Rows` array, until the frame closes.
    Tail,
    /// After the closing `]`.
    Done,
    /// A piece passed [`MAX_PIECE_BYTES`]; the rest of the body is ignored.
    Overflow,
}

/// The streaming splitter. Feed it body chunks with [`FrameReader::push`].
#[derive(Debug)]
pub struct FrameReader {
    mode: Mode,
    depth: usize,
    in_string: bool,
    escape: bool,
    frame: Vec<u8>,
    row: Vec<u8>,
    /// Byte offset in `frame` where the current depth-2 string began, when
    /// it is in key position.
    key_start: Option<usize>,
    /// The last complete depth-2 key and where it began in `frame`.
    last_key: Option<(Vec<u8>, usize)>,
    expect_key: bool,
    limit: usize,
}

impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            mode: Mode::Start,
            depth: 0,
            in_string: false,
            escape: false,
            frame: Vec::new(),
            row: Vec::new(),
            key_start: None,
            last_key: None,
            expect_key: false,
            limit: MAX_PIECE_BYTES,
        }
    }

    /// A reader whose pieces may hold at most `limit` bytes (tests).
    pub fn with_piece_limit(limit: usize) -> Self {
        Self {
            limit,
            ..Self::new()
        }
    }

    /// The piece limit, once a frame, header or row grew past it. The
    /// response cannot be read further: the caller fails the request.
    pub fn overflowed(&self) -> Option<usize> {
        (self.mode == Mode::Overflow).then_some(self.limit)
    }

    /// True once the closing `]` of the frame array was read.
    pub fn is_done(&self) -> bool {
        self.mode == Mode::Done
    }

    /// True when the reader is in the middle of a frame (the body ended
    /// early if it stays so).
    pub fn is_incomplete(&self) -> bool {
        self.mode != Mode::Done
    }

    /// Feed one chunk; returns the pieces it completed.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<FramePiece> {
        let mut out = Vec::new();
        for &b in chunk {
            self.step(b, &mut out);
            if self.frame.len() > self.limit || self.row.len() > self.limit {
                self.frame = Vec::new();
                self.row = Vec::new();
                self.mode = Mode::Overflow;
                break;
            }
        }
        out
    }

    fn step(&mut self, b: u8, out: &mut Vec<FramePiece>) {
        match self.mode {
            Mode::Done | Mode::Overflow => {}
            Mode::Start => {
                if b == b'[' {
                    self.mode = Mode::Between;
                    self.depth = 1;
                }
                // Whitespace and a UTF-8 byte-order mark are skipped.
            }
            Mode::Between => match b {
                b'{' | b'[' => {
                    self.frame.clear();
                    self.frame.push(b);
                    self.depth = 2;
                    self.mode = Mode::Header;
                    self.expect_key = b == b'{';
                    self.key_start = None;
                    self.last_key = None;
                }
                b']' => {
                    self.depth = 0;
                    self.mode = Mode::Done;
                }
                _ => {}
            },
            Mode::Header => self.step_header(b, out),
            Mode::Rows => match b {
                b'[' | b'{' => {
                    self.row.clear();
                    self.row.push(b);
                    self.depth = 4;
                    self.mode = Mode::Row;
                }
                b']' => {
                    self.depth = 2;
                    self.mode = Mode::Tail;
                }
                // Scalars directly in `Rows` are not part of the format;
                // they are skipped rather than mis-parsed.
                _ => {}
            },
            Mode::Row => {
                self.row.push(b);
                if self.scan_string(b) {
                    return;
                }
                match b {
                    b'[' | b'{' => self.depth += 1,
                    b']' | b'}' => {
                        self.depth -= 1;
                        if self.depth == 3 {
                            out.push(FramePiece::Row(std::mem::take(&mut self.row)));
                            self.mode = Mode::Rows;
                        }
                    }
                    _ => {}
                }
            }
            Mode::Tail => {
                if self.scan_string(b) {
                    return;
                }
                match b {
                    b'[' | b'{' => self.depth += 1,
                    b']' | b'}' => {
                        self.depth -= 1;
                        if self.depth == 1 {
                            out.push(FramePiece::TableEnd);
                            self.frame.clear();
                            self.mode = Mode::Between;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Track string state; returns true when `b` was inside (or closed) a
    /// string and needs no structural handling.
    fn scan_string(&mut self, b: u8) -> bool {
        if self.in_string {
            if self.escape {
                self.escape = false;
            } else if b == b'\\' {
                self.escape = true;
            } else if b == b'"' {
                self.in_string = false;
            }
            return true;
        }
        if b == b'"' {
            self.in_string = true;
            return true;
        }
        false
    }

    fn step_header(&mut self, b: u8, out: &mut Vec<FramePiece>) {
        let position = self.frame.len();
        self.frame.push(b);
        if self.in_string {
            let was_open = self.in_string;
            self.scan_string(b);
            if was_open
                && !self.in_string
                && let Some(start) = self.key_start.take()
            {
                // Key text without its quotes.
                let key = self.frame[start + 1..position].to_vec();
                self.last_key = Some((key, start));
            }
            return;
        }
        if b == b'"' {
            self.in_string = true;
            if self.depth == 2 && self.expect_key {
                self.key_start = Some(position);
            }
            return;
        }
        match b {
            b':' if self.depth == 2 => self.expect_key = false,
            b',' if self.depth == 2 => {
                self.expect_key = true;
                self.last_key = None;
            }
            b'[' if self.depth == 2
                && self
                    .last_key
                    .as_ref()
                    .is_some_and(|(key, _)| key.as_slice() == b"Rows") =>
            {
                // Close the header before `"Rows":` and hand it out.
                let start = self.last_key.take().map(|(_, s)| s).unwrap_or(position);
                let mut header = self.frame[..start].to_vec();
                while header
                    .last()
                    .is_some_and(|c| c.is_ascii_whitespace() || *c == b',')
                {
                    header.pop();
                }
                header.push(b'}');
                out.push(FramePiece::TableStart(header));
                self.frame.clear();
                self.depth = 3;
                self.mode = Mode::Rows;
            }
            b'[' | b'{' => self.depth += 1,
            b']' | b'}' => {
                self.depth -= 1;
                if self.depth == 1 {
                    out.push(FramePiece::Frame(std::mem::take(&mut self.frame)));
                    self.mode = Mode::Between;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(body: &[u8], chunk: usize) -> Vec<FramePiece> {
        let mut reader = FrameReader::new();
        let mut out = Vec::new();
        for part in body.chunks(chunk.max(1)) {
            out.extend(reader.push(part));
        }
        assert!(reader.is_done());
        out
    }

    fn text(piece: &FramePiece) -> String {
        match piece {
            FramePiece::Frame(b) | FramePiece::TableStart(b) | FramePiece::Row(b) => {
                String::from_utf8(b.clone()).unwrap()
            }
            FramePiece::TableEnd => "<end>".into(),
        }
    }

    #[test]
    fn splits_frames_tables_and_rows_at_every_chunk_size() {
        let body = r#"[{"FrameType":"DataSetHeader","Version":"v2.0"}
,{"FrameType":"DataTable","TableId":1,"TableKind":"PrimaryResult","Columns":[{"ColumnName":"s","ColumnType":"string"}],"Rows":[["a]\"[,{"],[null],{"OneApiErrors":[{"error":{"code":"x"}}]}]}
,{"FrameType":"DataSetCompletion","HasErrors":false}]"#.as_bytes();
        let expected = vec![
            r#"{"FrameType":"DataSetHeader","Version":"v2.0"}"#.to_string(),
            r#"{"FrameType":"DataTable","TableId":1,"TableKind":"PrimaryResult","Columns":[{"ColumnName":"s","ColumnType":"string"}]}"#.to_string(),
            r#"["a]\"[,{"]"#.to_string(),
            "[null]".to_string(),
            r#"{"OneApiErrors":[{"error":{"code":"x"}}]}"#.to_string(),
            "<end>".to_string(),
            r#"{"FrameType":"DataSetCompletion","HasErrors":false}"#.to_string(),
        ];
        for chunk in [1, 2, 3, 7, 64, 4096] {
            let pieces: Vec<String> = read_all(body, chunk).iter().map(text).collect();
            assert_eq!(pieces, expected, "chunk size {chunk}");
        }
    }

    #[test]
    fn a_key_named_rows_inside_a_value_does_not_split() {
        let body = r#"[{"FrameType":"X","Payload":{"Rows":[1,2]},"Note":"\"Rows\":["}]"#.as_bytes();
        let pieces = read_all(body, 5);
        assert_eq!(pieces.len(), 1);
        assert!(matches!(pieces[0], FramePiece::Frame(_)));
    }

    #[test]
    fn empty_rows_still_open_and_close_the_table() {
        let body = r#"[ {"FrameType":"DataTable","Columns":[],"Rows":[ ]} ]"#.as_bytes();
        let pieces: Vec<String> = read_all(body, 3).iter().map(text).collect();
        assert_eq!(
            pieces,
            vec![r#"{"FrameType":"DataTable","Columns":[]}"#, "<end>"]
        );
    }

    #[test]
    fn truncated_body_is_reported_incomplete() {
        let mut reader = FrameReader::new();
        reader.push(r#"[{"FrameType":"DataTable","Columns":[],"Rows":[[1],"#.as_bytes());
        assert!(reader.is_incomplete());
    }

    #[test]
    fn a_piece_past_the_limit_stops_the_reader() {
        // A row that never closes: the reader gives up instead of buffering it.
        let mut reader = FrameReader::with_piece_limit(16);
        let pieces = reader.push(
            r#"[{"FrameType":"DataTable","Columns":[],"Rows":[["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"#
                .as_bytes(),
        );
        assert!(pieces.is_empty(), "the oversized header is not handed out");
        assert_eq!(reader.overflowed(), Some(16));
        assert!(reader.push(b"]]}]").is_empty());
        assert!(reader.is_incomplete());
        // Within the limit nothing changes.
        let mut reader = FrameReader::with_piece_limit(64);
        let body = r#"[{"FrameType":"DataTable","Columns":[],"Rows":[[1]]}]"#.as_bytes();
        assert_eq!(reader.push(body).len(), 3);
        assert_eq!(reader.overflowed(), None);
    }
}
