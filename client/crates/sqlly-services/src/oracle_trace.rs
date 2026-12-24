//! Oracle 10046 Extended SQL Trace & TKPROF-style analyzer.
//!
//! Parses raw Oracle `.trc` files (`PARSING IN CURSOR`, `PARSE`, `EXEC`, `FETCH`,
//! `WAIT`, and `STAT` lines) into ranked per-cursor performance summaries,
//! wait-event rollups, and row-source execution plans — without requiring SSH
//! access to run `tkprof` on the database server. The parser reads line by line,
//! so a large file never has to fit in memory.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhaseTotals {
    pub count: u64,
    pub cpu_us: u64,
    pub elapsed_us: u64,
    pub disk_blocks: u64,
    pub query_blocks: u64,
    pub current_blocks: u64,
    pub rows: u64,
}

impl PhaseTotals {
    fn add(&mut self, cpu: u64, ela: u64, p: u64, cr: u64, cu: u64, r: u64) {
        for (total, value) in [
            (&mut self.count, 1),
            (&mut self.cpu_us, cpu),
            (&mut self.elapsed_us, ela),
            (&mut self.disk_blocks, p),
            (&mut self.query_blocks, cr),
            (&mut self.current_blocks, cu),
            (&mut self.rows, r),
        ] {
            *total = total.saturating_add(value);
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WaitSummary {
    pub event: String,
    pub count: u64,
    pub elapsed_us: u64,
    pub max_us: u64,
}

impl WaitSummary {
    fn record(waits: &mut BTreeMap<String, Self>, event: &str, elapsed_us: u64) {
        let wait = waits.entry(event.to_string()).or_insert_with(|| Self {
            event: event.to_string(),
            ..Self::default()
        });
        wait.count += 1;
        wait.elapsed_us = wait.elapsed_us.saturating_add(elapsed_us);
        wait.max_us = wait.max_us.max(elapsed_us);
    }

    fn ranked(waits: BTreeMap<String, Self>) -> Vec<Self> {
        let mut waits: Vec<Self> = waits.into_values().collect();
        waits.sort_by_key(|w| std::cmp::Reverse(w.elapsed_us));
        waits
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TracePlanLine {
    pub id: u32,
    pub parent_id: u32,
    pub rows: u64,
    pub operation: String,
    pub elapsed_us: u64,
    pub disk_reads: u64,
    pub consistent_gets: u64,
}

/// One SQL statement's totals. Oracle reuses cursor numbers for different
/// statements and runs one statement on several cursors, so statements are
/// told apart by SQL ID, not by cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CursorTraceSummary {
    /// The first cursor number the statement ran on.
    pub cursor_id: String,
    pub sql_id: Option<String>,
    /// The statement, cut at [`MAX_SQL_TEXT`] bytes. Empty when the trace
    /// began after the statement was parsed.
    pub sql_text: String,
    /// 0 for a statement the client sent, higher for one run by PL/SQL or by
    /// Oracle itself.
    pub depth: u32,
    pub parse: PhaseTotals,
    pub exec: PhaseTotals,
    pub fetch: PhaseTotals,
    pub waits: Vec<WaitSummary>,
    /// The plan of the statement's last traced run.
    pub plan_lines: Vec<TracePlanLine>,
}

impl CursorTraceSummary {
    pub fn total_elapsed_us(&self) -> u64 {
        self.parse.elapsed_us + self.exec.elapsed_us + self.fetch.elapsed_us
    }

    pub fn total_cpu_us(&self) -> u64 {
        self.parse.cpu_us + self.exec.cpu_us + self.fetch.cpu_us
    }

    pub fn total_logical_reads(&self) -> u64 {
        self.parse.query_blocks
            + self.parse.current_blocks
            + self.exec.query_blocks
            + self.exec.current_blocks
            + self.fetch.query_blocks
            + self.fetch.current_blocks
    }

    pub fn total_disk_reads(&self) -> u64 {
        self.parse.disk_blocks + self.exec.disk_blocks + self.fetch.disk_blocks
    }
}

/// A trace larger than this is refused rather than read for minutes.
pub const MAX_TRACE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// How much of one statement's text a report keeps.
pub const MAX_SQL_TEXT: usize = 16 * 1024;
/// How much of one line is looked at.
const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraceReport {
    /// Statements sorted descending by total elapsed time.
    pub cursors: Vec<CursorTraceSummary>,
    /// Global wait events across the entire trace sorted descending by elapsed time.
    pub global_waits: Vec<WaitSummary>,
    /// Time in statements the client sent. It already contains the time of
    /// the recursive statements they caused.
    pub total_elapsed_us: u64,
    pub total_cpu_us: u64,
    /// Time in recursive statements, also counted in their callers above.
    pub recursive_elapsed_us: u64,
    pub recursive_cpu_us: u64,
    /// Time between the first and the last event.
    pub duration_us: u64,
    /// Statements that failed to parse or run.
    pub errors: u64,
    /// Oracle stopped writing early: a file size limit or a full disk.
    pub truncated: bool,
}

/// Why a file gave no report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceReadError {
    Empty,
    /// Not an Oracle trace at all.
    NotATrace,
    /// An Oracle trace file, but SQL tracing was never on in it.
    NoSqlEvents,
    TooLarge {
        bytes: u64,
    },
    Cancelled,
    Io(String),
}

/// The value after `key=`, where the key starts a word: `r` is not found in
/// `cr=2`.
fn value_after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(found) = line[from..].find(key) {
        let at = from + found;
        let end = at + key.len();
        let starts_word = !line[..at].ends_with(|c: char| c.is_ascii_alphanumeric());
        if starts_word && let Some(value) = line[end..].strip_prefix('=') {
            return Some(value);
        }
        from = end;
    }
    None
}

fn parse_kv_u64(line: &str, key: &str) -> u64 {
    let rest = value_after(line, key).unwrap_or_default().trim_start();
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .map_or(rest, |end| &rest[..end]);
    digits.parse().unwrap_or(0)
}

fn parse_kv_str<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = value_after(line, key)?;
    if let Some(after_quote) = rest.strip_prefix('\'') {
        return after_quote.find('\'').map(|end| &after_quote[..end]);
    }
    let end = rest
        .find(|c: char| c.is_ascii_whitespace() || c == ',')
        .unwrap_or(rest.len());
    Some(&rest[..end])
}

fn extract_cursor_id(line: &str) -> Option<&str> {
    let rest = &line[line.find('#')? + 1..];
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

#[derive(Default)]
struct Statement {
    summary: CursorTraceSummary,
    waits: BTreeMap<String, WaitSummary>,
}

/// The statement text being read, up to its `END OF STMT`.
struct PendingSql {
    cursor: String,
    sql_id: Option<String>,
    depth: u32,
    text: String,
}

#[derive(Default)]
struct TraceParser {
    statements: Vec<Statement>,
    /// Statement index by SQL ID, or by text before Oracle wrote SQL IDs.
    by_key: HashMap<String, usize>,
    /// The statement each open cursor number stands for right now.
    by_cursor: HashMap<String, usize>,
    global_waits: BTreeMap<String, WaitSummary>,
    pending: Option<PendingSql>,
    first_tim: Option<u64>,
    last_tim: u64,
    /// SQL trace records seen, and whether the file opens like a trace.
    records: u64,
    oracle_header: bool,
    any_text: bool,
    report: TraceReport,
}

impl TraceParser {
    fn line(&mut self, line: &str) {
        let line = line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim();
        if let Some(pending) = &mut self.pending {
            if trimmed == "END OF STMT" {
                self.finish_sql();
            } else if pending.text.len() < MAX_SQL_TEXT {
                let room = MAX_SQL_TEXT - pending.text.len();
                pending
                    .text
                    .push_str(&line[..line.floor_char_boundary(room)]);
                pending.text.push('\n');
            }
            return;
        }
        if trimmed.is_empty() {
            return;
        }
        self.any_text = true;
        if trimmed.starts_with("PARSING IN CURSOR #") {
            self.records += 1;
            self.pending = extract_cursor_id(trimmed).map(|cursor| PendingSql {
                cursor: cursor.to_string(),
                sql_id: parse_kv_str(trimmed, "sqlid")
                    .filter(|id| !id.is_empty())
                    .map(str::to_string),
                depth: parse_kv_u64(trimmed, "dep") as u32,
                text: String::new(),
            });
        } else if trimmed.starts_with("PARSE ERROR #") || trimmed.starts_with("ERROR #") {
            self.records += 1;
            self.report.errors += 1;
        } else if trimmed.starts_with("PARSE #")
            || trimmed.starts_with("EXEC #")
            || trimmed.starts_with("FETCH #")
        {
            self.call(trimmed);
        } else if trimmed.starts_with("WAIT #") {
            self.wait(trimmed);
        } else if trimmed.starts_with("STAT #") {
            self.plan_line(trimmed);
        } else if trimmed.starts_with("Trace file ") || trimmed.starts_with("*** SESSION ID:") {
            self.oracle_header = true;
        } else if trimmed.starts_with("***")
            && (trimmed.contains("TRACE SUPPRESSED") || trimmed.contains("DUMP FILE SIZE"))
        {
            self.report.truncated = true;
        }
    }

    fn finish_sql(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        let text = pending.text.trim().to_string();
        let key = pending.sql_id.clone().unwrap_or_else(|| text.clone());
        let next = self.statements.len();
        let index = *self.by_key.entry(key).or_insert(next);
        if index == next {
            self.statements.push(Statement {
                summary: CursorTraceSummary {
                    cursor_id: pending.cursor.clone(),
                    sql_id: pending.sql_id,
                    sql_text: text,
                    depth: pending.depth,
                    ..CursorTraceSummary::default()
                },
                ..Statement::default()
            });
        } else {
            let summary = &mut self.statements[index].summary;
            summary.depth = summary.depth.min(pending.depth);
        }
        self.by_cursor.insert(pending.cursor, index);
    }

    fn see_time(&mut self, line: &str) {
        let tim = parse_kv_u64(line, "tim");
        if tim > 0 {
            self.first_tim.get_or_insert(tim);
            self.last_tim = self.last_tim.max(tim);
        }
    }

    fn call(&mut self, line: &str) {
        let Some(cursor) = extract_cursor_id(line) else {
            return;
        };
        self.records += 1;
        self.see_time(line);
        let [cpu, elapsed, p, cr, cu, r] =
            ["c", "e", "p", "cr", "cu", "r"].map(|key| parse_kv_u64(line, key));
        let depth = parse_kv_u64(line, "dep") as u32;
        let (elapsed_total, cpu_total) = if depth == 0 {
            (
                &mut self.report.total_elapsed_us,
                &mut self.report.total_cpu_us,
            )
        } else {
            (
                &mut self.report.recursive_elapsed_us,
                &mut self.report.recursive_cpu_us,
            )
        };
        *elapsed_total = elapsed_total.saturating_add(elapsed);
        *cpu_total = cpu_total.saturating_add(cpu);

        let index = match self.by_cursor.get(cursor) {
            Some(index) => *index,
            None => {
                self.statements.push(Statement {
                    summary: CursorTraceSummary {
                        cursor_id: cursor.to_string(),
                        depth,
                        ..CursorTraceSummary::default()
                    },
                    ..Statement::default()
                });
                let index = self.statements.len() - 1;
                self.by_cursor.insert(cursor.to_string(), index);
                index
            }
        };
        let summary = &mut self.statements[index].summary;
        let phase = if line.starts_with("PARSE") {
            &mut summary.parse
        } else if line.starts_with("EXEC") {
            &mut summary.exec
        } else {
            &mut summary.fetch
        };
        phase.add(cpu, elapsed, p, cr, cu, r);
    }

    fn wait(&mut self, line: &str) {
        let Some(cursor) = extract_cursor_id(line) else {
            return;
        };
        self.records += 1;
        self.see_time(line);
        let event = parse_kv_str(line, "nam").unwrap_or("unknown wait");
        let elapsed = parse_kv_u64(line, "ela");
        WaitSummary::record(&mut self.global_waits, event, elapsed);
        if let Some(index) = self.by_cursor.get(cursor) {
            WaitSummary::record(&mut self.statements[*index].waits, event, elapsed);
        }
    }

    fn plan_line(&mut self, line: &str) {
        self.records += 1;
        let Some(index) = extract_cursor_id(line).and_then(|c| self.by_cursor.get(c)) else {
            return;
        };
        // The operation is the last value and may hold quotes of its own.
        let op = value_after(line, "op").unwrap_or_default();
        let op = op.strip_prefix('\'').unwrap_or(op);
        let op = op.strip_suffix('\'').unwrap_or(op);
        let (operation, stats) = match op.rfind("(cr=") {
            Some(at) => (op[..at].trim_end(), &op[at..]),
            None => (op, ""),
        };
        let id = parse_kv_u64(line, "id") as u32;
        let plan = &mut self.statements[*index].summary.plan_lines;
        // Oracle writes the plan again for later runs.
        if plan.last().is_some_and(|last| id <= last.id) {
            plan.clear();
        }
        plan.push(TracePlanLine {
            id,
            parent_id: parse_kv_u64(line, "pid") as u32,
            rows: parse_kv_u64(line, "cnt"),
            operation: operation.to_string(),
            elapsed_us: parse_kv_u64(stats, "time"),
            disk_reads: parse_kv_u64(stats, "pr"),
            consistent_gets: parse_kv_u64(stats, "cr"),
        });
    }

    fn finish(mut self) -> TraceReport {
        self.finish_sql();
        let mut report = self.report;
        report.duration_us = self
            .first_tim
            .map_or(0, |first| self.last_tim.saturating_sub(first));
        report.global_waits = WaitSummary::ranked(self.global_waits);
        report.cursors = self
            .statements
            .into_iter()
            .map(|statement| CursorTraceSummary {
                waits: WaitSummary::ranked(statement.waits),
                ..statement.summary
            })
            .collect();
        report
            .cursors
            .sort_by_key(|c| std::cmp::Reverse(c.total_elapsed_us()));
        report
    }
}

/// Parse a raw Oracle 10046 `.trc` file into a structured TKPROF-style report.
pub fn parse_oracle_10046_trace(trace: &str) -> TraceReport {
    let mut parser = TraceParser::default();
    trace.lines().for_each(|line| parser.line(line));
    parser.finish()
}

/// Reads one line into `line`, keeping at most [`MAX_LINE`] bytes of it.
/// Returns the bytes consumed, 0 at the end of the input.
fn read_capped_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> std::io::Result<usize> {
    line.clear();
    let mut consumed = 0;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let newline = chunk.iter().position(|b| *b == b'\n');
        let used = newline.map_or(chunk.len(), |at| at + 1);
        let room = MAX_LINE.saturating_sub(line.len()).min(used);
        line.extend_from_slice(&chunk[..room]);
        reader.consume(used);
        consumed += used;
        if newline.is_some() || used == 0 {
            return Ok(consumed);
        }
    }
}

/// Parse a trace from a reader without loading it whole. `cancelled` is
/// asked as reading goes on.
pub fn read_oracle_10046_trace(
    reader: impl Read,
    cancelled: impl Fn() -> bool,
) -> Result<TraceReport, TraceReadError> {
    let mut reader = BufReader::with_capacity(256 * 1024, reader);
    let mut parser = TraceParser::default();
    let mut line = Vec::new();
    let mut total = 0u64;
    let mut lines = 0u64;
    loop {
        if lines.is_multiple_of(1024) && cancelled() {
            return Err(TraceReadError::Cancelled);
        }
        let read = read_capped_line(&mut reader, &mut line)
            .map_err(|e| TraceReadError::Io(e.to_string()))?;
        if read == 0 {
            break;
        }
        lines += 1;
        total += read as u64;
        if total > MAX_TRACE_BYTES {
            return Err(TraceReadError::TooLarge { bytes: total });
        }
        // A binary file is not worth reading to its end.
        if parser.records == 0 && !parser.oracle_header && line.contains(&0) {
            return Err(TraceReadError::NotATrace);
        }
        parser.line(&String::from_utf8_lossy(&line));
    }
    if parser.records > 0 {
        Ok(parser.finish())
    } else if parser.oracle_header {
        Err(TraceReadError::NoSqlEvents)
    } else if parser.any_text {
        Err(TraceReadError::NotATrace)
    } else {
        Err(TraceReadError::Empty)
    }
}

/// [`read_oracle_10046_trace`] on a file, refusing one over
/// [`MAX_TRACE_BYTES`] before reading any of it.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_oracle_10046_trace_file(
    path: &std::path::Path,
    cancelled: impl Fn() -> bool,
) -> Result<TraceReport, TraceReadError> {
    let io = |e: std::io::Error| TraceReadError::Io(e.to_string());
    let file = std::fs::File::open(path).map_err(io)?;
    let bytes = file.metadata().map_err(io)?.len();
    if bytes > MAX_TRACE_BYTES {
        return Err(TraceReadError::TooLarge { bytes });
    }
    read_oracle_10046_trace(file, cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_oracle_10046_trace_into_ranked_tkprof_summary() {
        let sample = r#"
PARSING IN CURSOR #140123 len=36 dep=0 uid=85 oct=3 lid=85 tim=100 hv=1 ad='0x1' sqlid='abc123def4567'
SELECT * FROM orders WHERE id = :1
END OF STMT
PARSE #140123:c=1000,e=1500,p=0,cr=2,cu=0,mis=1,r=0,dep=0,og=1,tim=101
EXEC #140123:c=500,e=700,p=0,cr=0,cu=0,mis=0,r=0,dep=0,og=1,tim=102
WAIT #140123: nam='db file sequential read' ela= 4200 file#=5 block#=100 blocks=1
WAIT #140123: nam='db file sequential read' ela= 1800 file#=5 block#=101 blocks=1
FETCH #140123:c=2500,e=8000,p=2,cr=15,cu=0,mis=0,r=1,dep=0,og=1,tim=110
STAT #140123 id=1 cnt=1 pid=0 pos=1 obj=500 op='TABLE ACCESS BY INDEX ROWID ORDERS (cr=15 pr=2 pw=0 time=7900 us)'
"#;
        let report = parse_oracle_10046_trace(sample);
        assert_eq!(report.cursors.len(), 1);
        let c = &report.cursors[0];
        assert_eq!(c.sql_id.as_deref(), Some("abc123def4567"));
        assert_eq!(c.sql_text, "SELECT * FROM orders WHERE id = :1");
        assert_eq!(c.total_cpu_us(), 4000);
        assert_eq!(c.total_elapsed_us(), 10200);
        assert_eq!(c.total_logical_reads(), 17);
        assert_eq!(c.total_disk_reads(), 2);
        assert_eq!(c.waits.len(), 1);
        assert_eq!(c.waits[0].event, "db file sequential read");
        assert_eq!(c.waits[0].count, 2);
        assert_eq!(c.waits[0].elapsed_us, 6000);
        assert_eq!(c.waits[0].max_us, 4200);
        assert_eq!(c.plan_lines.len(), 1);
        assert_eq!(c.plan_lines[0].rows, 1);
        assert!(
            c.plan_lines[0]
                .operation
                .contains("TABLE ACCESS BY INDEX ROWID")
        );
    }

    const REAL: &str = include_str!("../tests/fixtures/oracle/session_10046.trc");

    fn read(bytes: &[u8]) -> Result<TraceReport, TraceReadError> {
        read_oracle_10046_trace(bytes, || false)
    }

    #[test]
    fn reads_a_session_trace_with_reused_cursors_and_recursive_sql() {
        let report = read(REAL.as_bytes()).unwrap();
        assert_eq!(report, parse_oracle_10046_trace(REAL));
        assert_eq!(report, read(REAL.replace('\n', "\r\n").as_bytes()).unwrap());

        // Cursor #281473842485056 carries two statements, one after another.
        let by_id = |id: &str| {
            report
                .cursors
                .iter()
                .find(|c| c.sql_id.as_deref() == Some(id))
                .unwrap()
        };
        let block = by_id("9babjv8yq8ru3");
        let orders = by_id("7h35uxf5uhmm1");
        assert_eq!(block.cursor_id, orders.cursor_id);
        assert_eq!(block.exec.rows, 1);
        // Two runs, the second on another cursor.
        assert_eq!(orders.exec.count, 2);
        assert_eq!(orders.fetch.rows, 12);
        assert_eq!(orders.fetch.query_blocks, 24);
        assert_eq!(orders.total_elapsed_us(), 9_160);
        assert_eq!(orders.waits[0].event, "db file sequential read");
        assert!(orders.sql_text.contains("status <> 'it''s'"));
        // The plan of the last run only.
        assert_eq!(orders.plan_lines.len(), 2);
        assert_eq!(orders.plan_lines[1].operation, "TABLE ACCESS FULL ORDERS");
        assert_eq!(orders.plan_lines[1].parent_id, 1);
        assert_eq!(orders.plan_lines[1].elapsed_us, 3_900);
        assert_eq!(report.cursors[0], *orders);

        let recursive = by_id("acmvv4fhdc9zh");
        assert_eq!(recursive.depth, 1);
        assert_eq!(report.recursive_elapsed_us, 60);
        assert_eq!(report.total_elapsed_us, 9_160 + 82);
        assert_eq!(report.errors, 1);
        assert!(report.truncated);
        assert!(report.duration_us > 0);
    }

    #[test]
    fn unusable_files_say_why() {
        assert_eq!(read(b""), Err(TraceReadError::Empty));
        assert_eq!(read(b" \n\r\n"), Err(TraceReadError::Empty));
        assert_eq!(
            read(b"SELECT 1 FROM dual;\n"),
            Err(TraceReadError::NotATrace)
        );
        assert_eq!(read(b"\x7fELF\0\0\0"), Err(TraceReadError::NotATrace));
        assert_eq!(
            read(b"Trace file /x/FREE_ora_1.trc\n*** SESSION ID:(1.2)\n"),
            Err(TraceReadError::NoSqlEvents)
        );
        assert_eq!(
            read_oracle_10046_trace(REAL.as_bytes(), || true),
            Err(TraceReadError::Cancelled)
        );
    }

    #[test]
    fn huge_lines_and_cut_off_statements_stay_bounded() {
        let mut trace = b"PARSING IN CURSOR #1 len=9 dep=0 tim=5 sqlid='a'\n".to_vec();
        trace.extend(std::iter::repeat_n(b'x', 3 * MAX_LINE));
        trace.extend(b"\xff\nstill sql");
        let report = read(&trace).unwrap();
        assert_eq!(report.cursors.len(), 1);
        assert_eq!(report.cursors[0].sql_text.len(), MAX_SQL_TEXT);
    }

    #[test]
    fn a_missing_file_reports_the_system_error() {
        let missing = std::env::temp_dir().join("sqlly-no-such-trace.trc");
        assert!(matches!(
            read_oracle_10046_trace_file(&missing, || false),
            Err(TraceReadError::Io(_))
        ));
    }
}
