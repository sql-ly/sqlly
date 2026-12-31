//! A threshold on a tile's result, checked each time the tile refreshes.

use serde::{Deserialize, Serialize};

use crate::RawTable;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertWatch {
    /// The value in the first row.
    #[default]
    FirstRow,
    /// Any row's value.
    AnyRow,
    /// How many rows came back.
    RowCount,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Compare {
    #[default]
    #[serde(rename = ">")]
    Greater,
    #[serde(rename = ">=")]
    AtLeast,
    #[serde(rename = "<")]
    Less,
    #[serde(rename = "<=")]
    AtMost,
}

impl Compare {
    pub const ALL: [Self; 4] = [Self::Greater, Self::AtLeast, Self::Less, Self::AtMost];

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Greater => ">",
            Self::AtLeast => ">=",
            Self::Less => "<",
            Self::AtMost => "<=",
        }
    }

    fn holds(self, value: f64, limit: f64) -> bool {
        match self {
            Self::Greater => value > limit,
            Self::AtLeast => value >= limit,
            Self::Less => value < limit,
            Self::AtMost => value <= limit,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Alert {
    pub watch: AlertWatch,
    /// The first numeric column when absent. Not used for a row count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    pub compare: Compare,
    pub limit: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownReason {
    /// The watched column is not in the result, or holds no number.
    NoNumber,
    NoRows,
    /// The result was cut short and the rows that arrived do not settle it.
    CutShort,
}

/// What one result says about an alert.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reading {
    Over(f64),
    Within(f64),
    Unknown(UnknownReason),
}

impl Alert {
    pub fn read(&self, table: &RawTable) -> Reading {
        if self.watch == AlertWatch::RowCount {
            let count = table.rows.len() as f64;
            let over = self.compare.holds(count, self.limit);
            // More rows can only raise the count, so a cut result settles
            // "more than" once it is passed and never settles "fewer than".
            let settled = over == matches!(self.compare, Compare::Greater | Compare::AtLeast)
                || !table.truncated;
            return match (settled, over) {
                (false, _) => Reading::Unknown(UnknownReason::CutShort),
                (true, true) => Reading::Over(count),
                (true, false) => Reading::Within(count),
            };
        }
        if table.rows.is_empty() {
            return Reading::Unknown(UnknownReason::NoRows);
        }
        let Some(name) = self.column_in(table) else {
            return Reading::Unknown(UnknownReason::NoNumber);
        };
        let rows = match self.watch {
            AlertWatch::FirstRow => 0..1,
            _ => 0..table.rows.len(),
        };
        let mut seen = None;
        for row in rows {
            let Some(value) = table.number(row, &[&name]) else {
                continue;
            };
            if self.compare.holds(value, self.limit) {
                return Reading::Over(value);
            }
            seen.get_or_insert(value);
        }
        match seen {
            None => Reading::Unknown(UnknownReason::NoNumber),
            Some(_) if self.watch == AlertWatch::AnyRow && table.truncated => {
                Reading::Unknown(UnknownReason::CutShort)
            }
            Some(value) => Reading::Within(value),
        }
    }

    /// The column this alert reads in `table`.
    pub fn column_in(&self, table: &RawTable) -> Option<String> {
        match self.column.as_deref().filter(|c| !c.is_empty()) {
            Some(name) => table.column(&[name]).map(|i| table.columns[i].name.clone()),
            None => {
                let has_number = |c: &&sqlly_core::ResultColumn| {
                    (0..table.rows.len()).any(|r| table.number(r, &[&c.name]).is_some())
                };
                // A code such as "404" in a text column is not the figure to
                // watch while the result has a number column.
                let mut numeric = table.columns.iter().filter(|c| is_numeric(&c.data_type));
                numeric
                    .clone()
                    .find(has_number)
                    .or_else(|| numeric.next())
                    .or_else(|| table.columns.iter().find(has_number))
                    .map(|c| c.name.clone())
            }
        }
    }
}

fn is_numeric(data_type: &str) -> bool {
    ["int", "long", "real", "double", "decimal"]
        .iter()
        .any(|t| data_type.eq_ignore_ascii_case(t))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Notice {
    Fired(f64),
    Recovered(f64),
}

/// Whether an alert is firing, so it speaks once when that changes and not
/// on every refresh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlertState {
    pub firing: bool,
}

impl AlertState {
    /// An unknown reading changes nothing: a failed or cut result is not a
    /// recovery.
    pub fn step(&mut self, reading: Reading) -> Option<Notice> {
        match reading {
            Reading::Over(value) if !self.firing => {
                self.firing = true;
                Some(Notice::Fired(value))
            }
            Reading::Within(value) if self.firing => {
                self.firing = false;
                Some(Notice::Recovered(value))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(watch: AlertWatch, compare: Compare, limit: f64) -> Alert {
        Alert {
            watch,
            column: None,
            compare,
            limit,
        }
    }

    #[test]
    fn it_speaks_once_and_a_failed_reading_is_not_a_recovery() {
        let mut state = AlertState::default();
        assert_eq!(state.step(Reading::Within(1.0)), None);
        assert_eq!(state.step(Reading::Over(9.0)), Some(Notice::Fired(9.0)));
        assert_eq!(state.step(Reading::Over(10.0)), None);
        assert_eq!(state.step(Reading::Unknown(UnknownReason::NoRows)), None);
        assert!(state.firing);
        assert_eq!(
            state.step(Reading::Within(2.0)),
            Some(Notice::Recovered(2.0))
        );
    }

    #[test]
    fn a_cut_result_only_settles_what_it_can() {
        let mut table = RawTable::from_text(&["Name", "N"], &[&["a", "3"], &["b", "8"]]);
        table.truncated = true;
        let read = |watch, compare, limit| alert(watch, compare, limit).read(&table);
        let cut = Reading::Unknown(UnknownReason::CutShort);
        assert_eq!(
            read(AlertWatch::RowCount, Compare::Greater, 1.0),
            Reading::Over(2.0)
        );
        assert_eq!(read(AlertWatch::RowCount, Compare::Greater, 5.0), cut);
        assert_eq!(read(AlertWatch::RowCount, Compare::Less, 5.0), cut);
        assert_eq!(
            read(AlertWatch::RowCount, Compare::Less, 2.0),
            Reading::Within(2.0)
        );
        assert_eq!(
            read(AlertWatch::AnyRow, Compare::Greater, 7.0),
            Reading::Over(8.0)
        );
        assert_eq!(read(AlertWatch::AnyRow, Compare::Greater, 8.0), cut);
        assert_eq!(
            read(AlertWatch::FirstRow, Compare::Greater, 7.0),
            Reading::Within(3.0)
        );
    }

    #[test]
    fn a_number_column_comes_before_numbers_in_text() {
        let mut table = RawTable::from_text(&["Code", "Errors"], &[&["404", "3"]]);
        let watch = alert(AlertWatch::FirstRow, Compare::Greater, 100.0);
        assert_eq!(watch.column_in(&table).as_deref(), Some("Code"));
        table.columns[1].data_type = "long".into();
        assert_eq!(watch.read(&table), Reading::Within(3.0));
    }

    #[test]
    fn a_missing_column_is_unknown_not_fine() {
        let table = RawTable::from_text(&["N"], &[&["3"]]);
        let mut watch = alert(AlertWatch::FirstRow, Compare::Greater, 1.0);
        watch.column = Some("Gone".into());
        assert_eq!(
            watch.read(&table),
            Reading::Unknown(UnknownReason::NoNumber)
        );
        assert_eq!(
            alert(AlertWatch::AnyRow, Compare::Less, 1.0).read(&RawTable::default()),
            Reading::Unknown(UnknownReason::NoRows)
        );
    }
}
