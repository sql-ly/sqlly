//! Rows of capacity events or usage, from a KQL result, a CSV file or text
//! pasted from a report. Columns are found by name, ignoring case, spaces
//! and punctuation, so `Workspace name` and `workspaceName` are one column.

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};

use super::kql;

/// Rows read from one paste or file.
pub const MAX_ROWS: usize = 200_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// False when rows past [`MAX_ROWS`] were left out.
    pub complete: bool,
    /// What parted the columns of parsed text; `None` for rows that never
    /// were text.
    delimiter: Option<char>,
}

/// How a column writes its numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decimals {
    /// `1,234.5`
    Dot,
    /// `1.234,5`
    Comma,
    /// The column holds both ways, or nothing that tells them apart.
    Unclear,
}

/// The way one number is written. `Unclear` for `1.234` and `1,234`, which
/// are a thousand to one reader and one and a bit to another. `None` for a
/// number without separators.
fn decimals_of(text: &str) -> Option<Decimals> {
    let text = text.trim().trim_start_matches(['-', '+']);
    let (dot, comma) = (text.rfind('.'), text.rfind(','));
    let (at, own, other) = match (dot, comma) {
        (None, None) => return None,
        (Some(d), Some(c)) if d > c => return Some(Decimals::Dot),
        (Some(_), Some(_)) => return Some(Decimals::Comma),
        (Some(d), None) => (d, Decimals::Dot, Decimals::Comma),
        (None, Some(c)) => (c, Decimals::Comma, Decimals::Dot),
    };
    let (whole, part) = (&text[..at], &text[at + 1..]);
    if whole.contains(['.', ',']) {
        // Twice the same separator can only part thousands.
        return Some(other);
    }
    let grouped = part.len() == 3
        && part.bytes().all(|b| b.is_ascii_digit())
        && (1..=3).contains(&whole.len());
    Some(if grouped && !whole.starts_with('0') {
        Decimals::Unclear
    } else {
        own
    })
}

fn simplified(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

impl Table {
    pub fn new(columns: Vec<String>, rows: Vec<Vec<String>>) -> Self {
        Self {
            columns,
            rows,
            complete: true,
            delimiter: None,
        }
    }

    /// Why the rows may not be all there are. SQLLY's queries stop at
    /// [`kql::MAX_ROWS`], and an exported result does not say that it was cut.
    pub fn possibly_incomplete(&self) -> Option<&'static str> {
        (self.rows.len() >= kql::MAX_ROWS as usize).then_some(
            "possibly incomplete: the input has 50,000 rows or more, and SQLLY's queries stop at 50,000",
        )
    }

    /// Reads delimited text with a header row: tabs when the header has one
    /// (a paste from a grid), otherwise semicolons or commas, whichever the
    /// header has more of. Quoted fields may hold delimiters and line breaks.
    pub fn parse(text: &str) -> Self {
        let text = text.trim_start_matches('\u{feff}');
        let header = text.lines().next().unwrap_or_default();
        let count = |c: char| header.matches(c).count();
        let delimiter = if header.contains('\t') {
            '\t'
        } else if count(';') > count(',') {
            ';'
        } else {
            ','
        };
        let mut out = Self {
            complete: true,
            delimiter: Some(delimiter),
            ..Self::default()
        };
        let mut row: Vec<String> = Vec::new();
        let mut field = String::new();
        let mut quoted = false;
        let mut chars = text.chars().peekable();
        loop {
            let c = chars.next();
            match c {
                Some('"') if quoted => {
                    if chars.next_if_eq(&'"').is_some() {
                        field.push('"');
                    } else {
                        quoted = false;
                    }
                }
                Some(c) if quoted => field.push(c),
                Some('"') if field.is_empty() => quoted = true,
                Some(c) if c == delimiter => row.push(std::mem::take(&mut field)),
                Some('\r') => {}
                Some('\n') | None => {
                    row.push(std::mem::take(&mut field));
                    let row = std::mem::take(&mut row);
                    if row.iter().any(|f| !f.trim().is_empty()) {
                        if out.columns.is_empty() {
                            out.columns = row.iter().map(|c| c.trim().to_string()).collect();
                        } else if out.rows.len() < MAX_ROWS {
                            out.rows.push(row);
                        } else {
                            out.complete = false;
                            break;
                        }
                    }
                    if c.is_none() {
                        break;
                    }
                }
                Some(c) => field.push(c),
            }
        }
        out
    }

    /// How `column` writes its numbers, judged by all of its cells: one
    /// `12,5` settles what `1,234` means in the same column. Without such a
    /// cell a comma-separated file uses the dot, and a semicolon file or a
    /// paste stays unclear where a wrong guess would be off by a thousand.
    pub fn decimals(&self, column: Option<usize>) -> Decimals {
        let (mut dot, mut comma, mut unclear_dot, mut unclear_comma) = (false, false, false, false);
        for text in self.rows.iter().filter_map(|row| cell(row, column)) {
            match decimals_of(text) {
                Some(Decimals::Dot) => dot = true,
                Some(Decimals::Comma) => comma = true,
                Some(Decimals::Unclear) if text.contains('.') => unclear_dot = true,
                Some(Decimals::Unclear) => unclear_comma = true,
                None => {}
            }
        }
        match (dot, comma) {
            (true, true) => Decimals::Unclear,
            (true, false) => Decimals::Dot,
            (false, true) => Decimals::Comma,
            (false, false) => match self.delimiter {
                Some(';') if unclear_dot || unclear_comma => Decimals::Unclear,
                Some('\t') if unclear_dot => Decimals::Unclear,
                _ => Decimals::Dot,
            },
        }
    }

    /// The position of the first column whose name is one of `names`.
    pub fn column(&self, names: &[&str]) -> Option<usize> {
        names.iter().find_map(|name| {
            let wanted = simplified(name);
            self.columns.iter().position(|c| simplified(c) == wanted)
        })
    }
}

/// The trimmed cell; `None` when absent or empty.
pub fn cell(row: &[String], column: Option<usize>) -> Option<&str> {
    row.get(column?)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null"))
}

/// A number of a column that writes its numbers as `decimals` says. In an
/// unclear column only cells that can mean one thing are read.
pub fn number_in(text: &str, decimals: Decimals) -> Option<f64> {
    let own = match decimals {
        Decimals::Unclear => decimals_of(text).unwrap_or(Decimals::Dot),
        known => known,
    };
    match own {
        Decimals::Dot => number(text),
        Decimals::Comma => {
            let swapped: String = text
                .chars()
                .map(|c| match c {
                    '.' => ',',
                    ',' => '.',
                    c => c,
                })
                .collect();
            number(&swapped)
        }
        Decimals::Unclear => None,
    }
}

/// A plain number, or one with comma thousands separators in groups of
/// three. Anything unclear, such as `1.234,5`, is refused, not guessed.
pub fn number(text: &str) -> Option<f64> {
    let text = text.trim();
    let digits = if text.contains(',') {
        if text.find('.').is_some_and(|dot| text[dot..].contains(',')) {
            return None;
        }
        let whole = text.split('.').next()?;
        let mut groups = whole.trim_start_matches('-').split(',');
        let first = groups.next()?;
        if first.is_empty() || first.len() > 3 || groups.any(|g| g.len() != 3) {
            return None;
        }
        text.replace(',', "")
    } else {
        text.to_string()
    };
    if digits.contains(',')
        || digits
            .chars()
            .any(|c| c.is_alphabetic() && c != 'e' && c != 'E')
    {
        return None;
    }
    digits.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// A UTC time as events and KQL write it.
pub fn time(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Some(t.with_timezone(&Utc));
    }
    let bare = text
        .trim_end_matches(" UTC")
        .trim_end_matches('Z')
        .replacen('T', " ", 1);
    NaiveDateTime::parse_from_str(&bare, "%Y-%m-%d %H:%M:%S%.f")
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(&bare, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
        })
        .map(|t| t.and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_quotes_line_breaks_and_the_delimiter_of_the_header() {
        let t =
            Table::parse("\u{feff}Workspace name,CU (s)\r\n\"Sales, \"\"EU\"\"\nteam\",12\r\n\r\n");
        assert_eq!(t.rows, [["Sales, \"EU\"\nteam", "12"]]);
        assert_eq!(t.column(&["workspaceName"]), Some(0));
        assert_eq!(t.column(&["cus", "missing"]), Some(1));
        assert_eq!(Table::parse("a\tb,c\n1\t2").columns, ["a", "b,c"]);
        assert_eq!(Table::parse("a;b\n1;2,5").rows, [["1", "2,5"]]);
        assert!(Table::parse("").columns.is_empty());
    }

    #[test]
    fn a_table_as_long_as_a_query_may_be_cut_off() {
        let rows = |n: usize| Table::new(vec!["a".into()], vec![vec!["1".into()]; n]);
        let cap = kql::MAX_ROWS as usize;
        assert_eq!(rows(cap - 1).possibly_incomplete(), None);
        let why = rows(cap).possibly_incomplete().unwrap();
        assert!(why.contains("50,000") && cap == 50_000);
    }

    #[test]
    fn numbers_that_could_mean_two_things_are_refused() {
        assert_eq!(number("1,234,567.5"), Some(1_234_567.5));
        assert_eq!(number("12.5"), Some(12.5));
        assert_eq!(number("1e3"), Some(1000.0));
        for bad in ["1.234,5", "12,5", "1,23", "NaN", "inf", "5%", ""] {
            assert_eq!(number(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_column_settles_what_its_separators_mean() {
        let read = |text: &str| -> Vec<Option<f64>> {
            let t = Table::parse(text);
            let d = t.decimals(Some(1));
            t.rows.iter().map(|r| number_in(&r[1], d)).collect()
        };
        assert_eq!(
            read("w;cu\na;1,234\nb;12,5\nc;1.234,5\nd;7"),
            [Some(1.234), Some(12.5), Some(1234.5), Some(7.0)]
        );
        assert_eq!(read("w;cu\na;1.234\nb;12.5"), [Some(1.234), Some(12.5)]);
        // Nothing settles it: refused, and so counted as skipped.
        assert_eq!(read("w;cu\na;1,234\nb;500"), [None, Some(500.0)]);
        assert_eq!(read("w\tcu\na\t1.234"), [None]);
        assert_eq!(read("w\tcu\na\t1,234\nb\t950"), [Some(1234.0), Some(950.0)]);
        assert_eq!(read("w,cu\na,1.234"), [Some(1.234)]);
        assert_eq!(read("w\tcu\na\t12.5\nb\t12,5\nc\t1,234")[2], None);
    }

    #[test]
    fn event_times_parse_with_and_without_a_zone() {
        let want = time("2026-09-22T05:23:00Z").unwrap();
        assert_eq!(time("2026-09-22 05:23:00.0000000"), Some(want));
        assert_eq!(time("2026-09-22T05:23:00.0000000Z"), Some(want));
        assert_eq!(time("2026-09-22T07:23:00+02:00"), Some(want));
        assert!(time("2026-09-22").is_some());
        assert_eq!(time("22/09/2026"), None);
    }
}
