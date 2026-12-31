//! What became of a load. The rule: "loaded" is said only of records the
//! cluster confirmed, and a request that got no answer is neither loaded nor
//! failed, it is unknown.

use super::route::Route;
use crate::RawTable;

/// One command, request or file of a load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PieceResult {
    /// The cluster said the records are in the table.
    Landed { records: u64 },
    /// The ingestion service has the file; nothing is in the table yet.
    Queued {
        records: Option<u64>,
        source_id: String,
    },
    /// Refused as a whole: none of these records are in the table.
    Refused { records: u64, reason: String },
    /// Sent, and no answer came back. The records may or may not be there.
    NoAnswer { records: u64, reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every record is confirmed in the table.
    Complete,
    /// Some records are in the table and some are not, or may not be.
    Partial,
    /// Nothing landed.
    Nothing,
    /// The files are with the ingestion service; the result is still open.
    Waiting,
    /// Nothing is confirmed and something may have landed.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadReport {
    pub route: Route,
    /// Records in the file; `None` for a file sent unread.
    pub expected: Option<u64>,
    pub pieces: Vec<PieceResult>,
    /// The user stopped the load before every piece was sent.
    pub stopped: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub landed: u64,
    pub queued: u64,
    pub refused: u64,
    pub unknown: u64,
    /// Never sent.
    pub unsent: u64,
}

impl LoadReport {
    pub fn new(route: Route, expected: Option<u64>) -> Self {
        Self {
            route,
            expected,
            pieces: Vec::new(),
            stopped: false,
        }
    }

    pub fn tally(&self) -> Tally {
        let mut tally = Tally::default();
        for piece in &self.pieces {
            match piece {
                PieceResult::Landed { records } => tally.landed += records,
                PieceResult::Queued { records, .. } => tally.queued += records.unwrap_or(0),
                PieceResult::Refused { records, .. } => tally.refused += records,
                PieceResult::NoAnswer { records, .. } => tally.unknown += records,
            }
        }
        let sent = tally.landed + tally.queued + tally.refused + tally.unknown;
        tally.unsent = self.expected.unwrap_or(sent).saturating_sub(sent);
        tally
    }

    pub fn verdict(&self) -> Verdict {
        let has = |wanted: fn(&PieceResult) -> bool| self.pieces.iter().any(wanted);
        let landed = has(|p| matches!(p, PieceResult::Landed { .. }));
        let queued = has(|p| matches!(p, PieceResult::Queued { .. }));
        let refused = has(|p| matches!(p, PieceResult::Refused { .. }));
        let no_answer = has(|p| matches!(p, PieceResult::NoAnswer { .. }));
        let short = refused || no_answer || self.stopped || self.tally().unsent > 0;
        match (landed, queued) {
            (true, false) if !short => Verdict::Complete,
            (false, true) if !short => Verdict::Waiting,
            (false, false) if no_answer => Verdict::Unknown,
            (false, false) => Verdict::Nothing,
            _ => Verdict::Partial,
        }
    }

    pub fn first_reason(&self) -> Option<&str> {
        self.pieces.iter().find_map(|piece| match piece {
            PieceResult::Refused { reason, .. } | PieceResult::NoAnswer { reason, .. } => {
                Some(reason.as_str())
            }
            _ => None,
        })
    }
}

/// Whether an error is the cluster refusing the command itself, so that no
/// record landed. Only its own "bad request" code says so: a lost connection,
/// a timeout or an internal error can come after the data was stored.
pub fn is_refusal(error: &str) -> bool {
    error
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find(|word| word.starts_with("BadRequest") || word.starts_with("General_"))
        .is_some_and(|code| code.starts_with("BadRequest") || code == "General_BadRequest")
}

/// What the table holds under a load's tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// Exactly the records sent.
    All(u64),
    /// Fewer: more may still arrive for queued files.
    Some {
        found: u64,
        expected: u64,
    },
    /// More rows than this load has: the service has merged its data with
    /// other data, so they can no longer be told apart.
    Merged {
        found: u64,
        expected: u64,
    },
    /// Rows are there, and how many there should be is not known.
    Counted(u64),
    None,
    /// The answer was cut short or had no row counts.
    Unreadable,
}

/// Read the answer to [`super::commands::landed_command`].
pub fn found(table: &RawTable, expected: Option<u64>) -> Found {
    if table.truncated {
        return Found::Unreadable;
    }
    if table.rows.is_empty() {
        return Found::None;
    }
    let mut rows = 0u64;
    for row in 0..table.rows.len() {
        match table
            .integer(row, &["RowCount"])
            .and_then(|n| u64::try_from(n).ok())
        {
            Some(n) => rows += n,
            None => return Found::Unreadable,
        }
    }
    match expected {
        _ if rows == 0 => Found::None,
        None => Found::Counted(rows),
        Some(expected) if rows == expected => Found::All(rows),
        Some(expected) if rows < expected => Found::Some {
            found: rows,
            expected,
        },
        Some(expected) => Found::Merged {
            found: rows,
            expected,
        },
    }
}

/// `HasErrors` rows in the answer of `.ingest into`: `(failed, all)`.
/// `None` when the answer does not say.
pub fn failed_items(table: &RawTable) -> Option<(usize, usize)> {
    table.column(&["HasErrors"])?;
    let mut failed = 0;
    for row in 0..table.rows.len() {
        failed += usize::from(table.boolean(row, &["HasErrors"])?);
    }
    Some((failed, table.rows.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(expected: u64, pieces: Vec<PieceResult>) -> LoadReport {
        LoadReport {
            pieces,
            ..LoadReport::new(Route::Streaming, Some(expected))
        }
    }

    fn landed(records: u64) -> PieceResult {
        PieceResult::Landed { records }
    }

    fn refused(records: u64) -> PieceResult {
        PieceResult::Refused {
            records,
            reason: "no".into(),
        }
    }

    #[test]
    fn success_needs_every_record() {
        assert_eq!(
            report(5, vec![landed(3), landed(2)]).verdict(),
            Verdict::Complete
        );
        // The load ended early without a recorded failure.
        assert_eq!(report(5, vec![landed(3)]).verdict(), Verdict::Partial);
        assert_eq!(
            report(5, vec![landed(3), refused(2)]).verdict(),
            Verdict::Partial
        );
        assert_eq!(report(5, vec![refused(5)]).verdict(), Verdict::Nothing);
        assert_eq!(report(5, vec![]).verdict(), Verdict::Nothing);
        let mut stopped = report(3, vec![landed(3)]);
        stopped.stopped = true;
        assert_eq!(stopped.verdict(), Verdict::Partial);
    }

    #[test]
    fn only_a_bad_request_is_a_sure_refusal() {
        for refusal in [
            "BadRequest_EntityNotFound: Table 'T' was not found",
            "General_BadRequest: Syntax error: a recognition error occurred",
            "Request is invalid (BadRequest_SyntaxError).",
        ] {
            assert!(is_refusal(refusal), "{refusal}");
        }
        for open in [
            "timed out talking to https://help.kusto.windows.net after 60s",
            "General_InternalServerError: failed after BadRequest_Retry",
            "the cluster answered HTTP 502",
            "",
        ] {
            assert!(!is_refusal(open), "{open}");
        }
    }

    #[test]
    fn no_answer_is_not_a_failure_and_not_a_success() {
        let silent = PieceResult::NoAnswer {
            records: 2,
            reason: "timed out".into(),
        };
        assert_eq!(report(2, vec![silent.clone()]).verdict(), Verdict::Unknown);
        let mixed = report(9, vec![landed(3), silent]);
        assert_eq!(mixed.verdict(), Verdict::Partial);
        assert_eq!(
            mixed.tally(),
            Tally {
                landed: 3,
                unknown: 2,
                unsent: 4,
                ..Tally::default()
            }
        );
        assert_eq!(mixed.first_reason(), Some("timed out"));
    }

    #[test]
    fn queued_is_waiting_not_done() {
        let queued = |records| PieceResult::Queued {
            records,
            source_id: "id".into(),
        };
        assert_eq!(report(2, vec![queued(Some(2))]).verdict(), Verdict::Waiting);
        let unread = LoadReport {
            pieces: vec![queued(None)],
            ..LoadReport::new(Route::Queued, None)
        };
        assert_eq!(unread.verdict(), Verdict::Waiting);
        assert_eq!(
            report(4, vec![queued(Some(2)), refused(2)]).verdict(),
            Verdict::Partial
        );
    }

    #[test]
    fn rows_found_are_compared_with_rows_sent() {
        let table = RawTable::from_text(&["ExtentId", "RowCount"], &[&["a", "3"], &["b", "2"]]);
        assert_eq!(found(&table, Some(5)), Found::All(5));
        assert_eq!(
            found(&table, Some(6)),
            Found::Some {
                found: 5,
                expected: 6
            }
        );
        assert_eq!(
            found(&table, Some(4)),
            Found::Merged {
                found: 5,
                expected: 4
            }
        );
        assert_eq!(found(&table, None), Found::Counted(5));
        let mut cut = table.clone();
        cut.truncated = true;
        assert_eq!(found(&cut, Some(5)), Found::Unreadable);
        let renamed = RawTable::from_text(&["Other"], &[&["3"]]);
        assert_eq!(found(&renamed, Some(3)), Found::Unreadable);
        assert_eq!(
            found(&RawTable::from_text(&["RowCount"], &[]), Some(3)),
            Found::None
        );
    }

    #[test]
    fn a_silent_answer_is_not_error_free() {
        let table = RawTable::from_text(&["ExtentId", "HasErrors"], &[&["a", "0"], &["b", "1"]]);
        assert_eq!(failed_items(&table), Some((1, 2)));
        assert_eq!(
            failed_items(&RawTable::from_text(&["ExtentId"], &[&["a"]])),
            None
        );
    }
}
