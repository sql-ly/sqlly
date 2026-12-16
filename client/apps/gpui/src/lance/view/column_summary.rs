//! Column summaries for the Data grid: count, nulls, distinct values
//! (bounded), min/max and, for numbers, sum and average. A summary is either
//! of the rows on the current page (computed in memory) or of the whole
//! filtered table (one aggregate and one bounded DISTINCT statement pushed
//! to DataFusion), and always says which. Pure logic, no GPUI.

use sqlly_core::CellValue;
use sqlly_lance::DataType;

use super::super::backend::{PAGE_RELATION, TableRows, quote_identifier};
use super::paging::is_sortable;

/// Distinct values are counted up to this many; past it the summary says
/// "more than" instead of scanning on.
pub(crate) const DISTINCT_CAP: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SummaryScope {
    CurrentPage,
    /// Every row matching the page filter (or the whole table without one),
    /// at the page's version.
    FilteredTable,
}

/// What can be computed for a column of this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SummaryKind {
    /// Count, nulls, distinct, min/max, sum/avg.
    Numeric { integer: bool },
    /// Count, nulls, distinct, min/max.
    Ordered,
    /// Count and nulls only (lists, vectors, structs, binary).
    CountOnly,
}

impl SummaryKind {
    pub fn of(data_type: &DataType) -> Self {
        match data_type {
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64 => Self::Numeric { integer: true },
            DataType::Float16
            | DataType::Float32
            | DataType::Float64
            | DataType::Decimal128(_, _)
            | DataType::Decimal256(_, _) => Self::Numeric { integer: false },
            other if is_sortable(other) => Self::Ordered,
            _ => Self::CountOnly,
        }
    }

    fn ordered(self) -> bool {
        !matches!(self, Self::CountOnly)
    }

    fn numeric(self) -> bool {
        matches!(self, Self::Numeric { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DistinctCount {
    Exact(u64),
    /// More than [`DISTINCT_CAP`] non-null values; counting stopped.
    MoreThan(u64),
}

/// One summary. `None` for a statistic means "not available" for this
/// column type or scope, never zero.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ColumnSummary {
    pub column: String,
    pub scope: SummaryScope,
    pub version: u64,
    pub rows: u64,
    pub nulls: u64,
    pub distinct: Option<DistinctCount>,
    pub min: Option<String>,
    pub max: Option<String>,
    pub sum: Option<String>,
    pub average: Option<String>,
}

/// The statements for a whole-filtered-table summary over [`PAGE_RELATION`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SummaryStatements {
    pub aggregate: String,
    /// Absent for count-only columns.
    pub distinct: Option<String>,
}

pub(crate) fn summary_statements(
    column: &str,
    kind: SummaryKind,
    filter: Option<&str>,
) -> SummaryStatements {
    let quoted = quote_identifier(column);
    let mut select = vec![
        "COUNT(*) AS row_count".to_string(),
        format!("COUNT({quoted}) AS non_null_count"),
    ];
    if kind.ordered() {
        select.push(format!("MIN({quoted}) AS min_value"));
        select.push(format!("MAX({quoted}) AS max_value"));
    }
    if let SummaryKind::Numeric { integer } = kind {
        // Integer sums widen so a large table cannot overflow the column type.
        let summed = if integer {
            format!("CAST({quoted} AS DECIMAL(38, 0))")
        } else {
            quoted.clone()
        };
        select.push(format!("SUM({summed}) AS sum_value"));
        select.push(format!("AVG(CAST({quoted} AS DOUBLE)) AS avg_value"));
    }
    let filter_clause = filter
        .map(|filter| format!(" WHERE ({filter})"))
        .unwrap_or_default();
    let aggregate = format!(
        "SELECT {} FROM {PAGE_RELATION}{filter_clause}",
        select.join(", ")
    );
    let distinct = kind.ordered().then(|| {
        let mut predicate = format!("{quoted} IS NOT NULL");
        if let Some(filter) = filter {
            predicate = format!("({predicate}) AND ({filter})");
        }
        format!(
            "SELECT COUNT(*) AS distinct_count FROM (SELECT DISTINCT {quoted} FROM \
             {PAGE_RELATION} WHERE {predicate} LIMIT {}) AS distinct_sample",
            DISTINCT_CAP + 1
        )
    });
    SummaryStatements {
        aggregate,
        distinct,
    }
}

/// Builds the filtered-table summary from the statements' single rows.
pub(crate) fn table_summary(
    column: &str,
    kind: SummaryKind,
    version: u64,
    aggregate: &TableRows,
    distinct: Option<&TableRows>,
) -> Option<ColumnSummary> {
    let value = |rows: &TableRows, name: &str| -> Option<CellValue> {
        let index = rows.columns.iter().position(|got| got.name == name)?;
        rows.rows.first()?.get(index).cloned()
    };
    let rows = count(value(aggregate, "row_count")?)?;
    let non_null = count(value(aggregate, "non_null_count")?)?;
    let text = |name: &str| value(aggregate, name).and_then(display_value);
    let distinct = distinct
        .and_then(|rows| value(rows, "distinct_count"))
        .and_then(count)
        .map(capped_distinct);
    Some(ColumnSummary {
        column: column.to_string(),
        scope: SummaryScope::FilteredTable,
        version,
        rows,
        nulls: rows.saturating_sub(non_null),
        distinct,
        min: kind.ordered().then(|| text("min_value")).flatten(),
        max: kind.ordered().then(|| text("max_value")).flatten(),
        sum: kind.numeric().then(|| text("sum_value")).flatten(),
        average: kind.numeric().then(|| text("avg_value")).flatten(),
    })
}

/// The summary of one column over the rows on the page. Min/max and
/// sum/average are given only when every non-null value is a plain number
/// (or, for text columns, a string); values the page holds as formatted
/// text (decimals, timestamps) are left to the filtered-table summary.
pub(crate) fn page_summary(
    page: &TableRows,
    column: &str,
    kind: SummaryKind,
    lazy: bool,
) -> Option<ColumnSummary> {
    let index = page.columns.iter().position(|got| got.name == column)?;
    let values: Vec<&CellValue> = page
        .rows
        .iter()
        .map(|row| row.get(index).unwrap_or(&CellValue::Null))
        .collect();
    let rows = values.len() as u64;
    let mut summary = ColumnSummary {
        column: column.to_string(),
        scope: SummaryScope::CurrentPage,
        version: page.resolved_version,
        rows,
        nulls: 0,
        distinct: None,
        min: None,
        max: None,
        sum: None,
        average: None,
    };
    if lazy {
        // Vector cells hold placeholders until loaded; nothing to count.
        return Some(summary);
    }
    let present: Vec<&CellValue> = values
        .into_iter()
        .filter(|value| !matches!(value, CellValue::Null))
        .collect();
    summary.nulls = rows - present.len() as u64;
    if !kind.ordered() {
        return Some(summary);
    }
    let mut seen: Vec<&CellValue> = Vec::new();
    for value in &present {
        if !seen.contains(value) {
            seen.push(value);
        }
    }
    summary.distinct = Some(DistinctCount::Exact(seen.len() as u64));
    if kind.numeric() {
        let numbers: Option<Vec<f64>> = present
            .iter()
            .map(|value| match value {
                CellValue::I64(value) => Some(*value as f64),
                CellValue::F64(value) => Some(*value),
                _ => None,
            })
            .collect();
        let integers: Option<Vec<i64>> = present
            .iter()
            .map(|value| match value {
                CellValue::I64(value) => Some(*value),
                _ => None,
            })
            .collect();
        if let Some(numbers) = numbers.filter(|numbers| !numbers.is_empty()) {
            let min = numbers.iter().copied().fold(f64::INFINITY, f64::min);
            let max = numbers.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let total: f64 = numbers.iter().sum();
            match integers {
                Some(integers) => {
                    summary.min = integers.iter().min().map(i64::to_string);
                    summary.max = integers.iter().max().map(i64::to_string);
                    let sum: i128 = integers.iter().map(|value| i128::from(*value)).sum();
                    summary.sum = Some(sum.to_string());
                }
                None => {
                    summary.min = Some(min.to_string());
                    summary.max = Some(max.to_string());
                    summary.sum = Some(total.to_string());
                }
            }
            summary.average = Some((total / numbers.len() as f64).to_string());
        }
    } else {
        let texts: Option<Vec<&str>> = present
            .iter()
            .map(|value| match value {
                CellValue::String(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let text_column = page.columns[index].data_type.contains("Utf8");
        if let Some(texts) = texts.filter(|_| text_column) {
            summary.min = texts.iter().min().map(|text| text.to_string());
            summary.max = texts.iter().max().map(|text| text.to_string());
        }
    }
    Some(summary)
}

fn capped_distinct(value: u64) -> DistinctCount {
    if value > DISTINCT_CAP as u64 {
        DistinctCount::MoreThan(DISTINCT_CAP as u64)
    } else {
        DistinctCount::Exact(value)
    }
}

fn count(value: CellValue) -> Option<u64> {
    match value {
        CellValue::I64(value) => u64::try_from(value).ok(),
        CellValue::String(text) => text.parse().ok(),
        _ => None,
    }
}

/// A statistic as shown; SQL NULL (an all-null column) is "not available".
pub(crate) fn display_value(value: CellValue) -> Option<String> {
    match value {
        CellValue::Null => None,
        CellValue::Bool(value) => Some(value.to_string()),
        CellValue::I64(value) => Some(value.to_string()),
        CellValue::F64(value) => Some(value.to_string()),
        CellValue::String(text) => Some(text),
        CellValue::Bytes(bytes) => Some(format!("{} bytes", bytes.len())),
    }
}

#[cfg(test)]
mod tests {
    use sqlly_core::ResultColumn;

    use super::*;

    fn rows(columns: &[(&str, &str)], values: Vec<Vec<CellValue>>) -> TableRows {
        TableRows {
            columns: columns
                .iter()
                .map(|(name, data_type)| ResultColumn {
                    name: name.to_string(),
                    data_type: data_type.to_string(),
                    nullable: true,
                })
                .collect(),
            rows: values,
            resolved_version: 9,
        }
    }

    #[test]
    fn kinds_follow_the_arrow_type() {
        assert_eq!(
            SummaryKind::of(&DataType::Int32),
            SummaryKind::Numeric { integer: true }
        );
        assert_eq!(
            SummaryKind::of(&DataType::Decimal128(10, 2)),
            SummaryKind::Numeric { integer: false }
        );
        assert_eq!(SummaryKind::of(&DataType::Utf8), SummaryKind::Ordered);
        assert_eq!(SummaryKind::of(&DataType::Binary), SummaryKind::CountOnly);
        let vector = DataType::FixedSizeList(
            std::sync::Arc::new(sqlly_lance::Field::new("item", DataType::Float32, true)),
            4,
        );
        assert_eq!(SummaryKind::of(&vector), SummaryKind::CountOnly);
    }

    #[test]
    fn filtered_table_statements_push_the_filter_and_bound_distinct() {
        let statements = summary_statements(
            "price",
            SummaryKind::Numeric { integer: true },
            Some("region = 'eu'"),
        );
        assert_eq!(
            statements.aggregate,
            "SELECT COUNT(*) AS row_count, COUNT(\"price\") AS non_null_count, \
             MIN(\"price\") AS min_value, MAX(\"price\") AS max_value, \
             SUM(CAST(\"price\" AS DECIMAL(38, 0))) AS sum_value, \
             AVG(CAST(\"price\" AS DOUBLE)) AS avg_value FROM lance_page WHERE (region = 'eu')"
        );
        assert_eq!(
            statements.distinct.as_deref(),
            Some(
                "SELECT COUNT(*) AS distinct_count FROM (SELECT DISTINCT \"price\" FROM \
                 lance_page WHERE (\"price\" IS NOT NULL) AND (region = 'eu') LIMIT 10001) \
                 AS distinct_sample"
            )
        );
        let count_only = summary_statements("embedding", SummaryKind::CountOnly, None);
        assert_eq!(
            count_only.aggregate,
            "SELECT COUNT(*) AS row_count, COUNT(\"embedding\") AS non_null_count FROM lance_page"
        );
        assert_eq!(count_only.distinct, None);
    }

    #[test]
    fn table_summaries_read_the_aggregate_row_and_cap_distinct() {
        let aggregate = rows(
            &[
                ("row_count", "Int64"),
                ("non_null_count", "Int64"),
                ("min_value", "Int64"),
                ("max_value", "Int64"),
                ("sum_value", "Decimal128(38, 0)"),
                ("avg_value", "Float64"),
            ],
            vec![vec![
                CellValue::I64(50_000),
                CellValue::I64(49_990),
                CellValue::I64(-3),
                CellValue::I64(99),
                CellValue::String("123456".into()),
                CellValue::F64(2.5),
            ]],
        );
        let distinct = rows(
            &[("distinct_count", "Int64")],
            vec![vec![CellValue::I64(10_001)]],
        );
        let summary = table_summary(
            "price",
            SummaryKind::Numeric { integer: true },
            7,
            &aggregate,
            Some(&distinct),
        )
        .unwrap();
        assert_eq!(summary.scope, SummaryScope::FilteredTable);
        assert_eq!(summary.version, 7);
        assert_eq!((summary.rows, summary.nulls), (50_000, 10));
        assert_eq!(summary.distinct, Some(DistinctCount::MoreThan(10_000)));
        assert_eq!(summary.min.as_deref(), Some("-3"));
        assert_eq!(summary.sum.as_deref(), Some("123456"));
        assert_eq!(summary.average.as_deref(), Some("2.5"));

        let exact = rows(
            &[("distinct_count", "Int64")],
            vec![vec![CellValue::I64(4)]],
        );
        let all_null = rows(
            &[
                ("row_count", "Int64"),
                ("non_null_count", "Int64"),
                ("min_value", "Utf8"),
                ("max_value", "Utf8"),
            ],
            vec![vec![
                CellValue::I64(2),
                CellValue::I64(0),
                CellValue::Null,
                CellValue::Null,
            ]],
        );
        let text = table_summary("t", SummaryKind::Ordered, 7, &all_null, Some(&exact)).unwrap();
        assert_eq!(text.distinct, Some(DistinctCount::Exact(4)));
        assert_eq!(text.min, None, "an all-null column has no minimum");
        assert_eq!(text.sum, None, "text columns have no sum");
        assert!(table_summary("t", SummaryKind::Ordered, 7, &exact, None).is_none());
    }

    #[test]
    fn page_summaries_cover_only_the_rows_shown() {
        let page = rows(
            &[("id", "Int64"), ("text", "Utf8"), ("score", "Float64")],
            vec![
                vec![
                    CellValue::I64(3),
                    CellValue::String("b".into()),
                    CellValue::F64(0.5),
                ],
                vec![CellValue::I64(1), CellValue::Null, CellValue::F64(1.5)],
                vec![
                    CellValue::I64(3),
                    CellValue::String("a".into()),
                    CellValue::Null,
                ],
            ],
        );
        let ids = page_summary(&page, "id", SummaryKind::Numeric { integer: true }, false).unwrap();
        assert_eq!(ids.scope, SummaryScope::CurrentPage);
        assert_eq!(ids.version, 9);
        assert_eq!((ids.rows, ids.nulls), (3, 0));
        assert_eq!(ids.distinct, Some(DistinctCount::Exact(2)));
        assert_eq!(
            (ids.min.as_deref(), ids.max.as_deref(), ids.sum.as_deref()),
            (Some("1"), Some("3"), Some("7"))
        );
        assert_eq!(ids.average.as_deref(), Some(&*(7.0f64 / 3.0).to_string()));

        let text = page_summary(&page, "text", SummaryKind::Ordered, false).unwrap();
        assert_eq!(text.nulls, 1);
        assert_eq!(
            (text.min.as_deref(), text.max.as_deref()),
            (Some("a"), Some("b"))
        );
        assert_eq!(text.sum, None);

        let score = page_summary(
            &page,
            "score",
            SummaryKind::Numeric { integer: false },
            false,
        )
        .unwrap();
        assert_eq!(score.sum.as_deref(), Some("2"));
        assert_eq!(score.average.as_deref(), Some("1"));

        let vector = page_summary(&page, "text", SummaryKind::CountOnly, true).unwrap();
        assert_eq!((vector.rows, vector.nulls, vector.distinct), (3, 0, None));
        assert!(page_summary(&page, "missing", SummaryKind::Ordered, false).is_none());

        // Decimals arrive as text on the page: no page min/max is guessed.
        let decimals = rows(
            &[("amount", "Decimal128(10, 2)")],
            vec![vec![CellValue::String("10.50".into())]],
        );
        let amount = page_summary(
            &decimals,
            "amount",
            SummaryKind::Numeric { integer: false },
            false,
        )
        .unwrap();
        assert_eq!((amount.min, amount.sum), (None, None));
    }
}
