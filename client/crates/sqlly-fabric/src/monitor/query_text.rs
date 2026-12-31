//! Query text as the reads bring it: for a long query only its start. Cut
//! SQL can still be valid and do more than the query did (an `UPDATE` without
//! its `WHERE`), so it must never pass for the whole query.

use super::rows::{Row, Rows};

/// Characters read of a query in a listing.
pub const TEXT_LIMIT: usize = 4000;
/// Characters read of the example of a query shape or plan.
pub const EXAMPLE_LIMIT: usize = 1000;
/// SQLly's own query runner shortens a cell to 8 KiB, and by up to three
/// bytes more to keep the last character whole.
const CELL_BYTES: usize = 8 * 1024 - 3;
/// Ends text that was cut, wherever it is shown.
pub const CUT_MARK: &str = " …";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryText {
    pub text: String,
    /// The query is longer than `text`, or ends exactly at the limit.
    pub cut: bool,
}

impl QueryText {
    /// The text in `column`, of which the read asked for `limit` characters.
    pub fn read(row: &Row<'_>, column: &str, limit: usize) -> Option<Self> {
        Some(Self {
            text: row.string(column)?,
            cut: is_cut(row.text(column)?, limit),
        })
    }

    /// The text to show, marked when it was cut.
    pub fn shown(&self) -> String {
        if self.cut {
            format!("{}{CUT_MARK}", self.text)
        } else {
            self.text.clone()
        }
    }
}

/// `raw` is the text as it came, before spaces are trimmed off. SQL Server
/// counts characters in UTF-16 units or whole ones, by collation; the units
/// are never fewer.
fn is_cut(raw: &str, limit: usize) -> bool {
    raw.len() >= CELL_BYTES || raw.encode_utf16().count() >= limit
}

/// A cell of a listing with the mark, if `column` holds query text that was
/// cut. The `command` of running sessions is a short statement type.
pub fn marked(column: &str, raw: &str) -> Option<String> {
    let limit = match column.to_ascii_lowercase().as_str() {
        "command" | "last_run_command" | "query_text" => TEXT_LIMIT,
        "sample_command" => EXAMPLE_LIMIT,
        _ => return None,
    };
    is_cut(raw, limit).then(|| format!("{}{CUT_MARK}", raw.trim_end()))
}

/// Puts `instead` in place of each text in `columns` that `may_show` does not
/// accept. A text that was cut may name more tables than can be seen, so it is
/// replaced too. `limit` is what the read asked for. Returns how many.
pub fn hold_back(
    rows: &mut Rows,
    columns: &[&str],
    limit: usize,
    instead: &str,
    may_show: impl Fn(&str) -> bool,
) -> usize {
    let mut held_back = 0;
    for row in &mut rows.rows {
        for (cell, column) in row.iter_mut().zip(&rows.columns) {
            if !columns.iter().any(|own| column.eq_ignore_ascii_case(own)) {
                continue;
            }
            let hide = |raw: &str| !raw.trim().is_empty() && (is_cut(raw, limit) || !may_show(raw));
            if cell.as_deref().is_some_and(hide) {
                *cell = Some(instead.to_string());
                held_back += 1;
            }
        }
    }
    held_back
}

/// Marks the cut query text of a listing.
pub fn mark_cut(rows: &mut Rows) {
    let columns = &rows.columns;
    for row in &mut rows.rows {
        for (cell, column) in row.iter_mut().zip(columns) {
            if let Some(shown) = cell.as_deref().and_then(|raw| marked(column, raw)) {
                *cell = Some(shown);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(raw: &str, limit: usize) -> QueryText {
        let rows = Rows::new(&["command"], vec![vec![Some(raw.to_string())]]);
        QueryText::read(&rows.iter().next().unwrap(), "command", limit).unwrap()
    }

    #[test]
    fn a_cut_is_seen_although_spaces_at_the_ends_are_trimmed() {
        let raw = format!("\n UPDATE t SET a = {} ", "1".repeat(EXAMPLE_LIMIT - 20));
        assert_eq!(raw.len(), EXAMPLE_LIMIT);
        let text = read(&raw, EXAMPLE_LIMIT);
        assert!(text.text.len() < EXAMPLE_LIMIT && text.cut);
        assert!(text.shown().ends_with(CUT_MARK));
        let short = read(&raw[1..], EXAMPLE_LIMIT);
        assert!(!short.cut && !short.shown().contains('…'));
    }

    #[test]
    fn a_cell_shortened_by_bytes_counts_as_cut() {
        // 4,000 characters of three bytes arrive as 8 KiB.
        assert!(read(&"表".repeat(CELL_BYTES / 3 + 1), TEXT_LIMIT).cut);
        assert!(!read(&"表".repeat(2000), TEXT_LIMIT).cut);
    }

    #[test]
    fn texts_that_may_not_be_shown_or_were_cut_are_replaced() {
        let text = |s: &str| Some(s.to_string());
        let mut rows = Rows::new(
            &["login_name", "Command"],
            vec![
                vec![text("vault"), text("SELECT 1")],
                vec![text("a"), text("SELECT * FROM vault")],
                vec![text("a"), text(&"x".repeat(50))],
                vec![text("a"), None],
            ],
        );
        let may = |sql: &str| !sql.contains("vault");
        assert_eq!(hold_back(&mut rows, &["command"], 50, "[no]", may), 2);
        let shown: Vec<_> = rows.rows.iter().map(|r| r[1].as_deref()).collect();
        assert_eq!(shown, [Some("SELECT 1"), Some("[no]"), Some("[no]"), None]);
        assert_eq!(rows.rows[0][0].as_deref(), Some("vault"));
    }

    #[test]
    fn only_query_text_is_marked() {
        let long = "x".repeat(EXAMPLE_LIMIT);
        assert!(marked("sample_command", &long).is_some());
        assert_eq!(marked("command", &long), None);
        assert_eq!(marked("label", &"x".repeat(TEXT_LIMIT)), None);
        let sql = crate::insights::long_running_queries_sql(1)
            + &crate::insights::frequently_run_queries_sql(1);
        assert_eq!(
            sql.matches(&format!("LEFT(last_run_command, {TEXT_LIMIT})"))
                .count(),
            2
        );
    }
}
