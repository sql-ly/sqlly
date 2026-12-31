//! Conditional formatting: which rule a row or cell falls under. When rules
//! conflict the last one wins, as in the web UI:
//! <https://learn.microsoft.com/azure/data-explorer/dashboard-conditional-formatting>.

use serde::{Deserialize, Serialize};
use sqlly_core::CellValue;

use super::bind::{cell_text, parse_datetime};
use crate::RawTable;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleColor {
    #[default]
    Red,
    Yellow,
    Green,
    Blue,
}

impl RuleColor {
    pub const ALL: [Self; 4] = [Self::Red, Self::Yellow, Self::Green, Self::Blue];
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    #[default]
    TrafficLights,
    Cold,
    Warm,
    Blue,
    Red,
    Yellow,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConditionOp {
    #[default]
    #[serde(rename = ">")]
    Greater,
    #[serde(rename = ">=")]
    AtLeast,
    #[serde(rename = "<")]
    Less,
    #[serde(rename = "<=")]
    AtMost,
    #[serde(rename = "==")]
    Equal,
    #[serde(rename = "!=")]
    NotEqual,
    /// Both ends included.
    #[serde(rename = "between")]
    Between,
}

impl ConditionOp {
    pub const ALL: [Self; 7] = [
        Self::Greater,
        Self::AtLeast,
        Self::Less,
        Self::AtMost,
        Self::Equal,
        Self::NotEqual,
        Self::Between,
    ];

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Greater => ">",
            Self::AtLeast => ">=",
            Self::Less => "<",
            Self::AtMost => "<=",
            Self::Equal => "==",
            Self::NotEqual => "!=",
            Self::Between => "between",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Condition {
    /// The tile's main column when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    pub op: ConditionOp,
    /// One value, or the two ends of `between`.
    pub values: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "to", content = "column", rename_all = "snake_case")]
pub enum ApplyTo {
    #[default]
    Row,
    /// The tile's main column when absent.
    Column(Option<String>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuleKind {
    Condition {
        /// One matching condition is enough; otherwise all must match.
        #[serde(default)]
        any: bool,
        conditions: Vec<Condition>,
        #[serde(default)]
        color: Option<RuleColor>,
        #[serde(default)]
        bold: bool,
        #[serde(default)]
        tag: String,
    },
    Value {
        #[serde(default)]
        column: Option<String>,
        theme: Theme,
        #[serde(default)]
        min: Option<f64>,
        #[serde(default)]
        max: Option<f64>,
        #[serde(default)]
        reverse: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColorRule {
    pub id: String,
    pub name: String,
    pub apply: ApplyTo,
    pub kind: RuleKind,
}

/// How a figure is drawn under the rule that applies to it.
#[derive(Clone, Debug, PartialEq)]
pub struct Paint {
    pub color: Option<RuleColor>,
    pub bold: bool,
    pub tag: Option<String>,
}

fn holds(condition: &Condition, table: &RawTable, row: usize, main: usize) -> bool {
    let column = match &condition.column {
        Some(name) => match table.column(&[name]) {
            Some(column) => column,
            None => return false,
        },
        None => main,
    };
    let (Some(cell), Some(first)) = (
        table.rows.get(row).and_then(|r| r.get(column)),
        condition.values.first(),
    ) else {
        return false;
    };
    let text_column = table
        .columns
        .get(column)
        .is_some_and(|c| c.data_type.eq_ignore_ascii_case("string"));
    let order = |wanted: &str| compare(cell, wanted, text_column);
    use std::cmp::Ordering::{Equal, Greater, Less};
    match condition.op {
        ConditionOp::Greater => order(first) == Some(Greater),
        ConditionOp::AtLeast => matches!(order(first), Some(Greater | Equal)),
        ConditionOp::Less => order(first) == Some(Less),
        ConditionOp::AtMost => matches!(order(first), Some(Less | Equal)),
        ConditionOp::Equal => order(first) == Some(Equal),
        ConditionOp::NotEqual => matches!(order(first), Some(Less | Greater)),
        ConditionOp::Between => condition.values.get(1).is_some_and(|last| {
            matches!(order(first), Some(Greater | Equal))
                && matches!(order(last), Some(Less | Equal))
        }),
    }
}

/// By number, then by length of time, by time and by text. `None` for null and for a number
/// against a text that is not one, so no rule matches it.
fn compare(cell: &CellValue, wanted: &str, text_column: bool) -> Option<std::cmp::Ordering> {
    let text = cell_text(cell)?;
    if text_column {
        return Some(text.as_str().cmp(wanted));
    }
    let wanted = wanted.trim();
    if let Ok(left) = text.trim().parse::<f64>() {
        return left.partial_cmp(&wanted.parse::<f64>().ok()?);
    }
    if let (Some(left), Some(right)) = (
        crate::activity::timespan_seconds(&text),
        crate::schema_script::timespan_seconds(wanted),
    ) {
        return left.partial_cmp(&right);
    }
    if let (Some(left), Some(right)) = (parse_datetime(&text), parse_datetime(wanted)) {
        return Some(left.cmp(&right));
    }
    Some(text.as_str().cmp(wanted))
}

/// The last condition rule `row` falls under.
pub fn matching_rule<'r>(
    rules: &'r [ColorRule],
    table: &RawTable,
    row: usize,
    main: usize,
) -> Option<&'r ColorRule> {
    rules.iter().rev().find(|rule| match &rule.kind {
        RuleKind::Condition {
            any, conditions, ..
        } => {
            let mut results = conditions.iter().map(|c| holds(c, table, row, main));
            !conditions.is_empty()
                && if *any {
                    results.any(|r| r)
                } else {
                    results.all(|r| r)
                }
        }
        RuleKind::Value { .. } => false,
    })
}

/// How the figure in `row` of a stat is drawn.
pub fn paint(rules: &[ColorRule], table: &RawTable, row: usize, main: usize) -> Option<Paint> {
    match &matching_rule(rules, table, row, main)?.kind {
        RuleKind::Condition {
            color, bold, tag, ..
        } => Some(Paint {
            color: *color,
            bold: *bold,
            tag: Some(tag.trim())
                .filter(|t| !t.is_empty())
                .map(str::to_string),
        }),
        RuleKind::Value { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str, any: bool, conditions: &[(&str, ConditionOp, &[&str])]) -> ColorRule {
        ColorRule {
            id: name.into(),
            name: name.into(),
            apply: ApplyTo::Row,
            kind: RuleKind::Condition {
                any,
                conditions: conditions
                    .iter()
                    .map(|(column, op, values)| Condition {
                        column: (!column.is_empty()).then(|| column.to_string()),
                        op: *op,
                        values: values.iter().map(|v| v.to_string()).collect(),
                    })
                    .collect(),
                color: Some(RuleColor::Red),
                bold: false,
                tag: name.into(),
            },
        }
    }

    fn table() -> RawTable {
        let mut table = RawTable::from_text(&["Level", "Count"], &[&["Error", "9"], &["Info", ""]]);
        table.columns[1].data_type = "long".into();
        table.rows[0][1] = CellValue::I64(9);
        table.rows[1][1] = CellValue::Null;
        table
    }

    #[test]
    fn the_last_matching_rule_wins_and_nulls_match_nothing() {
        let rules = [
            rule("low", false, &[("Count", ConditionOp::AtLeast, &["9"])]),
            rule(
                "high",
                false,
                &[("Count", ConditionOp::Between, &["5", "9"])],
            ),
            rule("none", false, &[]),
            rule("gone", false, &[("Missing", ConditionOp::NotEqual, &["1"])]),
            rule(
                "null",
                false,
                &[("Count", ConditionOp::NotEqual, &["1000"])],
            ),
        ];
        let found = |row| matching_rule(&rules[..4], &table(), row, 0).map(|r| r.name.as_str());
        assert_eq!(found(0), Some("high"));
        assert_eq!(found(1), None);
        assert!(matching_rule(&rules, &table(), 1, 0).is_none());
    }

    #[test]
    fn numbers_compare_as_numbers_and_text_as_text() {
        assert_eq!(
            compare(&CellValue::I64(9), "10", false),
            Some(std::cmp::Ordering::Less)
        );
        assert_eq!(compare(&CellValue::I64(9), "ten", false), None);
        // As text, ten days would come before nine.
        for wanted in ["9.00:00:00", "9d"] {
            assert_eq!(
                compare(&CellValue::String("10.00:00:00".into()), wanted, false),
                Some(std::cmp::Ordering::Greater)
            );
        }
        assert_eq!(
            compare(&CellValue::String("9".into()), "10", true),
            Some(std::cmp::Ordering::Greater)
        );
        let both = rule(
            "both",
            false,
            &[
                ("", ConditionOp::Equal, &["Error"]),
                ("Count", ConditionOp::Greater, &["10"]),
            ],
        );
        assert!(matching_rule(std::slice::from_ref(&both), &table(), 0, 0).is_none());
        let either = ColorRule {
            kind: match both.kind {
                RuleKind::Condition {
                    conditions,
                    color,
                    bold,
                    tag,
                    ..
                } => RuleKind::Condition {
                    any: true,
                    conditions,
                    color,
                    bold,
                    tag,
                },
                other => other,
            },
            ..both
        };
        let painted = paint(&[either], &table(), 0, 0).unwrap();
        assert_eq!(painted.tag.as_deref(), Some("both"));
    }
}
