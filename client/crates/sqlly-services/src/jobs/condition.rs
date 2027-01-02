//! When a result is worth a message. A condition is true, false or unknown.
//! Unknown is its own answer: a result that is cut short, has no value or
//! lacks the column never counts as "false".

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlly_core::CellValue;

use crate::analytics::assertions::{
    Assertion, AssertionContext, AssertionSpec, AssertionStatus, CompareOp, evaluate,
};
use crate::analytics::kpi::{Aggregate, ValueSource, evaluate_value};
use crate::analytics::value::finite_number;
use crate::analytics::{Completeness, OutputView};
use crate::tool_read::ToolTable;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Condition {
    /// The query returns rows.
    Rows {
        #[serde(default = "one")]
        at_least: u64,
    },
    /// A number compared with a limit: the first row's, or an aggregate.
    Value {
        column: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        aggregate: Option<Aggregate>,
        is: CompareOp,
        limit: f64,
    },
    /// The rows differ from the last complete run, in any order.
    Changed,
    /// The newest time in the column is older than this.
    Freshness {
        column: String,
        max_age_seconds: u64,
        /// For times without a zone; UTC when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        time_zone: Option<String>,
    },
}

fn one() -> u64 {
    1
}

impl Condition {
    /// The short form: `rows`, `rows >= 5`, `changed`, `total > 100`,
    /// `sum(total) > 100`, `age(updated_at) > 3600` (seconds).
    pub fn parse(text: &str) -> Result<Self, String> {
        const OPS: [(&str, CompareOp); 6] = [
            (">=", CompareOp::Ge),
            ("<=", CompareOp::Le),
            ("!=", CompareOp::Ne),
            (">", CompareOp::Gt),
            ("<", CompareOp::Lt),
            ("=", CompareOp::Eq),
        ];
        let text = text.trim();
        match text {
            "rows" => return Ok(Condition::Rows { at_least: 1 }),
            "changed" => return Ok(Condition::Changed),
            _ => {}
        }
        let wrong = || {
            "a condition reads: rows, rows >= 5, changed, total > 100, sum(total) > 100 or age(updated_at) > 3600"
                .to_string()
        };
        // From the right: a column's name may hold any of these.
        let (at, sign, is) = OPS
            .iter()
            .filter_map(|(sign, op)| text.rfind(sign).map(|at| (at, *sign, *op)))
            .max_by_key(|(at, sign, _)| (at + sign.len(), sign.len()))
            .ok_or_else(wrong)?;
        let subject = text[..at].trim();
        let limit: f64 = text[at + sign.len()..]
            .trim()
            .parse()
            .map_err(|_| wrong())?;
        if subject.is_empty() || !limit.is_finite() {
            return Err(wrong());
        }
        let whole = || {
            (limit >= 0.0 && limit.fract() == 0.0 && limit <= 9e15)
                .then_some(limit as u64)
                .ok_or_else(|| "this condition needs a whole number".to_string())
        };
        if subject == "rows" {
            return match is {
                CompareOp::Ge => Ok(Condition::Rows { at_least: whole()? }),
                CompareOp::Gt => Ok(Condition::Rows {
                    at_least: whole()? + 1,
                }),
                _ => Err("rows can be compared with >= or >".into()),
            };
        }
        let call = subject
            .strip_suffix(')')
            .and_then(|call| call.split_once('('))
            .map(|(name, column)| (name.trim(), column.trim().to_string()));
        if let Some(("age", column)) = &call {
            if is != CompareOp::Gt {
                return Err("an age can be compared with >".into());
            }
            return Ok(Condition::Freshness {
                column: column.clone(),
                max_age_seconds: whole()?,
                time_zone: None,
            });
        }
        let aggregate = call.and_then(|(name, column)| {
            let aggregate = serde_json::from_value(serde_json::Value::String(name.into())).ok()?;
            Some((aggregate, column))
        });
        let (aggregate, column) = match aggregate {
            Some((aggregate, column)) => (Some(aggregate), column),
            // `count(*)` in another spelling is still a column's name.
            None => (None, subject.to_string()),
        };
        Ok(Condition::Value {
            column,
            aggregate,
            is,
            limit,
        })
    }
}

/// Explanations name columns and limits, never a value: the column may be a
/// masked one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finding {
    True(String),
    False(String),
    /// The first run of `changed`: nothing to compare with yet.
    Baseline,
    Unknown(String),
}

/// What `changed` remembers: a salted digest, so the state file says
/// nothing about the rows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub salt: String,
    pub digest: String,
    pub rows: u64,
}

fn write_cell(hash: &mut Sha256, cell: &CellValue) {
    let mut part = |tag: u8, bytes: &[u8]| {
        hash.update([tag]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    match cell {
        CellValue::Null => part(0, &[]),
        CellValue::Bool(b) => part(1, &[u8::from(*b)]),
        CellValue::I64(n) => part(2, &n.to_le_bytes()),
        CellValue::F64(f) => part(3, &f.to_bits().to_le_bytes()),
        CellValue::String(s) => part(4, s.as_bytes()),
        CellValue::Bytes(b) => part(5, b),
    }
}

/// The same rows give the same digest whatever order the server used.
fn digest(table: &ToolTable, salt: &str) -> Seen {
    let mut rows: Vec<[u8; 32]> = table
        .rows
        .iter()
        .map(|row| {
            let mut hash = Sha256::new();
            hash.update(salt.as_bytes());
            for cell in row {
                write_cell(&mut hash, cell);
            }
            hash.finalize().into()
        })
        .collect();
    rows.sort_unstable();
    let mut whole = Sha256::new();
    whole.update(salt.as_bytes());
    for column in &table.columns {
        write_cell(&mut whole, &CellValue::String(column.name.clone()));
    }
    for row in &rows {
        whole.update(row);
    }
    Seen {
        salt: salt.to_string(),
        digest: hex(&whole.finalize()),
        rows: table.rows.len() as u64,
    }
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

const CUT: &str = "the result was cut short, so its rows are not all known";

/// Judge a finished read. The second value replaces what `changed`
/// remembered; `None` leaves it alone.
pub fn judge(
    condition: &Condition,
    table: &ToolTable,
    now: NaiveDateTime,
    seen: Option<&Seen>,
) -> (Finding, Option<Seen>) {
    let completeness = if table.truncated {
        Completeness::Truncated {
            cap: table.rows.len() as u64,
        }
    } else {
        Completeness::Complete
    };
    let view = OutputView::new(&table.columns, &table.rows, completeness);
    let rows = table.rows.len() as u64;
    let finding = match condition {
        Condition::Rows { at_least } => {
            // Enough rows are enough, also when there were more.
            if rows >= *at_least {
                let more = if table.truncated { "more than " } else { "" };
                Finding::True(format!("the query returned {more}{rows} rows"))
            } else if table.truncated {
                Finding::Unknown(CUT.into())
            } else {
                Finding::False(format!("the query returned {rows} rows"))
            }
        }
        Condition::Value {
            column,
            aggregate,
            is,
            limit,
        } => match value(table, &view, column, *aggregate) {
            Ok(value) => {
                let text = format!("{} {} {limit}", described(column, *aggregate), words(*is));
                if is.holds(value, *limit) {
                    Finding::True(format!("{text}: yes"))
                } else {
                    Finding::False(format!("{text}: no"))
                }
            }
            Err(reason) => Finding::Unknown(reason),
        },
        Condition::Changed => {
            if table.truncated {
                return (Finding::Unknown(CUT.into()), None);
            }
            let salt = seen.map_or_else(
                || uuid::Uuid::new_v4().simple().to_string(),
                |seen| seen.salt.clone(),
            );
            let current = digest(table, &salt);
            let finding = match seen {
                None => Finding::Baseline,
                Some(seen) if *seen == current => {
                    Finding::False("the result is the same as last time".into())
                }
                Some(seen) => Finding::True(format!(
                    "the result changed since the last run ({} rows before, {rows} now)",
                    seen.rows
                )),
            };
            return (finding, Some(current));
        }
        Condition::Freshness {
            column,
            max_age_seconds,
            time_zone,
        } => freshness(
            table,
            view,
            now,
            column,
            *max_age_seconds,
            time_zone.clone(),
        ),
    };
    (finding, None)
}

fn described(column: &str, aggregate: Option<Aggregate>) -> String {
    match aggregate.and_then(|a| serde_json::to_value(a).ok()) {
        Some(serde_json::Value::String(name)) => format!("{name} of {column}"),
        _ => column.to_string(),
    }
}

fn words(op: CompareOp) -> &'static str {
    match op {
        CompareOp::Lt => "is below",
        CompareOp::Le => "is at most",
        CompareOp::Gt => "is above",
        CompareOp::Ge => "is at least",
        CompareOp::Eq => "is exactly",
        CompareOp::Ne => "is not",
    }
}

fn value(
    table: &ToolTable,
    view: &OutputView<'_>,
    column: &str,
    aggregate: Option<Aggregate>,
) -> Result<f64, String> {
    let index = view
        .column_index(column)
        .ok_or_else(|| format!("the result has no column {column}"))?;
    if table.rows.is_empty() {
        return Err("the query returned no rows, so there is no value".into());
    }
    let source = match aggregate {
        None => ValueSource::Cell {
            column: Some(column.to_string()),
            row: 0,
        },
        Some(aggregate) => {
            if table.truncated {
                return Err(CUT.into());
            }
            // The aggregate would leave text out and still give a number.
            let not_a_number = !aggregate.is_count()
                && table.rows.iter().any(|row| {
                    row.get(index).is_some_and(|cell| {
                        !matches!(cell, CellValue::Null) && finite_number(cell).is_none()
                    })
                });
            let all_null = !aggregate.is_count()
                && table
                    .rows
                    .iter()
                    .all(|row| matches!(row.get(index), None | Some(CellValue::Null)));
            if not_a_number || all_null {
                return Err(format!("{column} is not a number in every row"));
            }
            ValueSource::Aggregate {
                column: column.to_string(),
                aggregate,
            }
        }
    };
    evaluate_value(view, &source).map_err(|_| format!("{column} has no number to compare"))
}

fn freshness(
    table: &ToolTable,
    view: OutputView<'_>,
    now: NaiveDateTime,
    column: &str,
    max_age_seconds: u64,
    time_zone: Option<String>,
) -> Finding {
    let Some(index) = view.column_index(column) else {
        return Finding::Unknown(format!("the result has no column {column}"));
    };
    let any = table
        .rows
        .iter()
        .any(|row| !matches!(row.get(index), None | Some(CellValue::Null)));
    if !any {
        return Finding::Unknown(format!("{column} has no time, so its age is not known"));
    }
    let spec = AssertionSpec::from(Assertion::Freshness {
        column: column.to_string(),
        max_age_seconds,
        warn_age_seconds: None,
        time_zone,
    });
    let mut context = AssertionContext::new(view);
    context.now = Some(now);
    let limit = format!("the newest {column} is older than {max_age_seconds} seconds");
    match evaluate(&spec, &context).status {
        AssertionStatus::Fail => Finding::True(format!("{limit}: yes")),
        AssertionStatus::Pass => Finding::False(format!("{limit}: no")),
        AssertionStatus::Warn => Finding::Unknown(format!("the newest {column} is in the future")),
        AssertionStatus::Inconclusive => Finding::Unknown(CUT.into()),
        AssertionStatus::Error => Finding::Unknown(format!("{column} could not be read as a time")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::ResultColumn;

    fn table(rows: Vec<Vec<CellValue>>) -> ToolTable {
        ToolTable {
            columns: vec![ResultColumn {
                name: "n".into(),
                data_type: "bigint".into(),
                nullable: true,
            }],
            rows,
            truncated: false,
        }
    }

    fn now() -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 12, 27)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
    }

    fn find(condition: &Condition, table: &ToolTable) -> Finding {
        judge(condition, table, now(), None).0
    }

    fn above(aggregate: Option<Aggregate>) -> Condition {
        Condition::Value {
            column: "n".into(),
            aggregate,
            is: CompareOp::Gt,
            limit: 10.0,
        }
    }

    #[test]
    fn the_short_form_says_what_it_reads() {
        let value = |column: &str, aggregate, is, limit| Condition::Value {
            column: column.into(),
            aggregate,
            is,
            limit,
        };
        for (text, wanted) in [
            ("rows", Condition::Rows { at_least: 1 }),
            ("rows > 4", Condition::Rows { at_least: 5 }),
            ("changed", Condition::Changed),
            ("total >= -1.5", value("total", None, CompareOp::Ge, -1.5)),
            (
                "sum(a > b) != 3",
                value("a > b", Some(Aggregate::Sum), CompareOp::Ne, 3.0),
            ),
            (
                "age(updated_at) > 60",
                Condition::Freshness {
                    column: "updated_at".into(),
                    max_age_seconds: 60,
                    time_zone: None,
                },
            ),
        ] {
            assert_eq!(Condition::parse(text), Ok(wanted), "{text}");
        }
        for text in [
            "",
            "total",
            "> 5",
            "total > x",
            "rows < 3",
            "total > inf",
            "age(a) > 1.5",
        ] {
            assert!(Condition::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn rows_decide_and_a_cut_result_is_not_a_no() {
        let rows = Condition::Rows { at_least: 2 };
        let mut one = table(vec![vec![CellValue::I64(1)]]);
        assert!(matches!(find(&rows, &one), Finding::False(_)));
        one.truncated = true;
        assert!(matches!(find(&rows, &one), Finding::Unknown(_)));
        let mut two = table(vec![vec![CellValue::I64(1)]; 2]);
        two.truncated = true;
        assert!(matches!(find(&rows, &two), Finding::True(_)));
    }

    #[test]
    fn a_missing_value_is_unknown_never_false() {
        for empty in [
            table(vec![]),
            table(vec![vec![CellValue::Null]]),
            table(vec![vec![CellValue::String("n/a".into())]]),
        ] {
            for aggregate in [None, Some(Aggregate::Sum), Some(Aggregate::Max)] {
                let found = find(&above(aggregate), &empty);
                assert!(
                    matches!(found, Finding::Unknown(_)),
                    "{aggregate:?}: {found:?}"
                );
            }
        }
        let other = Condition::Value {
            column: "gone".into(),
            aggregate: None,
            is: CompareOp::Lt,
            limit: 1.0,
        };
        let full = table(vec![vec![CellValue::I64(4)], vec![CellValue::I64(8)]]);
        assert!(matches!(find(&other, &full), Finding::Unknown(_)));
        assert!(matches!(find(&above(None), &full), Finding::False(_)));
        assert!(matches!(
            find(&above(Some(Aggregate::Sum)), &full),
            Finding::True(_)
        ));
    }

    #[test]
    fn a_change_is_seen_whatever_the_order_and_the_first_run_only_remembers() {
        let first = table(vec![vec![CellValue::I64(1)], vec![CellValue::I64(2)]]);
        let (finding, seen) = judge(&Condition::Changed, &first, now(), None);
        assert_eq!(finding, Finding::Baseline);
        let seen = seen.unwrap();
        let turned = table(vec![vec![CellValue::I64(2)], vec![CellValue::I64(1)]]);
        let (finding, _) = judge(&Condition::Changed, &turned, now(), Some(&seen));
        assert!(matches!(finding, Finding::False(_)));
        let doubled = table(vec![vec![CellValue::I64(1)], vec![CellValue::I64(1)]]);
        let (finding, _) = judge(&Condition::Changed, &doubled, now(), Some(&seen));
        assert!(matches!(finding, Finding::True(_)));
        let mut cut = turned;
        cut.truncated = true;
        let (finding, kept) = judge(&Condition::Changed, &cut, now(), Some(&seen));
        assert!(matches!(finding, Finding::Unknown(_)));
        assert_eq!(kept, None, "a cut result does not become the new memory");
    }

    #[test]
    fn freshness_needs_a_time() {
        let fresh = Condition::Freshness {
            column: "n".into(),
            max_age_seconds: 3600,
            time_zone: None,
        };
        let at = |text: &str| table(vec![vec![CellValue::String(text.into())]]);
        assert!(matches!(
            find(&fresh, &at("2026-12-27 11:30:00")),
            Finding::False(_)
        ));
        assert!(matches!(
            find(&fresh, &at("2026-12-27 09:00:00")),
            Finding::True(_)
        ));
        for unknown in [
            table(vec![]),
            table(vec![vec![CellValue::Null]]),
            at("soon"),
        ] {
            assert!(matches!(find(&fresh, &unknown), Finding::Unknown(_)));
        }
    }
}
