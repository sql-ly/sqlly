//! Column descriptions for result grids: which source tables a result's
//! columns come from, how one comment lookup per table is folded into
//! per-column text, and how that text joins the header tooltip. Pure and
//! GPUI-free; `results::column_comments` runs the lookups and repaints.

use std::collections::HashMap;
use std::sync::Arc;

use sqlly_core::{ConnectionKind, DatabaseType};
use sqlly_services::ObjectCommentRow;

use crate::result_cell_format::ColumnSource;

/// One source table of a result, as the statement named it (dequoted), with
/// the lookup key folded to lower case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceTable {
    pub database: Option<String>,
    pub schema: Option<String>,
    pub table: String,
}

impl SourceTable {
    /// The table behind an identifier chain (`table`, `schema.table`, or
    /// `database.schema.table`); longer chains (linked servers) are skipped.
    pub fn from_chain(chain: &[String]) -> Option<Self> {
        let non_empty = |s: &String| (!s.is_empty()).then(|| s.clone());
        match chain {
            [table] => Some(Self {
                database: None,
                schema: None,
                table: non_empty(table)?,
            }),
            [schema, table] => Some(Self {
                database: None,
                schema: non_empty(schema),
                table: non_empty(table)?,
            }),
            [database, schema, table] => Some(Self {
                database: non_empty(database),
                schema: non_empty(schema),
                table: non_empty(table)?,
            }),
            _ => None,
        }
    }

    /// Case-folded cache key.
    pub fn key(&self) -> SourceTable {
        let fold = |s: &Option<String>| s.as_ref().map(|s| s.to_lowercase());
        SourceTable {
            database: fold(&self.database),
            schema: fold(&self.schema),
            table: self.table.to_lowercase(),
        }
    }
}

/// The descriptions of one table: its own and its columns', keyed by the
/// lower-cased column name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableComments {
    pub table: Option<String>,
    pub columns: HashMap<String, String>,
}

impl TableComments {
    pub fn column(&self, name: &str) -> Option<&str> {
        self.columns.get(&name.to_lowercase()).map(String::as_str)
    }
}

/// The schema an unqualified table name resolves to when the same name
/// exists in several schemas, for engines with a fixed default.
fn default_schema(db: DatabaseType) -> Option<&'static str> {
    match db.connection_kind() {
        ConnectionKind::Tds => Some("dbo"),
        ConnectionKind::PostgresWire => Some("public"),
        ConnectionKind::DuckDbFile => Some("main"),
        _ => None,
    }
}

/// Fold the rows of one table lookup into [`TableComments`]. The lookup
/// matched names ignoring case, so an unqualified name can hit the same
/// table name in several schemas: the engine's default schema wins, and
/// with no default the result is empty rather than a guess.
pub fn table_comments_from_rows(
    rows: &[ObjectCommentRow],
    source: &SourceTable,
    db: DatabaseType,
) -> TableComments {
    let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
    let mut schemas: Vec<&str> = Vec::new();
    for row in rows {
        if !same(&row.table, &source.table) {
            continue;
        }
        if !schemas.iter().any(|s| same(s, &row.schema)) {
            schemas.push(&row.schema);
        }
    }
    let chosen = match schemas.as_slice() {
        [] => return TableComments::default(),
        [only] => only.to_string(),
        many => match default_schema(db).and_then(|d| many.iter().find(|s| same(s, d))) {
            Some(found) => found.to_string(),
            None => return TableComments::default(),
        },
    };
    let mut out = TableComments::default();
    for row in rows {
        if !same(&row.schema, &chosen) || !same(&row.table, &source.table) {
            continue;
        }
        match &row.column {
            None => out.table = Some(row.comment.clone()),
            Some(column) => {
                out.columns
                    .entry(column.to_lowercase())
                    .or_insert_with(|| row.comment.clone());
            }
        }
    }
    out
}

/// The distinct source tables (by case-folded key) of a result's columns.
pub fn source_tables(sources: &[Option<ColumnSource>]) -> Vec<SourceTable> {
    let mut out: Vec<SourceTable> = Vec::new();
    for source in sources.iter().flatten() {
        let Some(table) = SourceTable::from_chain(&source.table) else {
            continue;
        };
        if !out.iter().any(|t| t.key() == table.key()) {
            out.push(table);
        }
    }
    out
}

/// Each result column's description, from the looked-up tables (keyed by
/// [`SourceTable::key`]). Columns without a certain source, or whose table
/// has no description for them, get `None`.
pub fn column_comments_for(
    sources: &[Option<ColumnSource>],
    tables: &HashMap<SourceTable, Arc<TableComments>>,
) -> Vec<Option<String>> {
    sources
        .iter()
        .map(|source| {
            let source = source.as_ref()?;
            let key = SourceTable::from_chain(&source.table)?.key();
            tables.get(&key)?.column(&source.column).map(str::to_string)
        })
        .collect()
}

/// The header tooltip once a column's description is known: the
/// description first, then the provenance line the grid already showed.
pub fn tooltip_with_comment(comment: &str, existing: Option<&str>) -> String {
    match existing.filter(|e| !e.is_empty()) {
        Some(existing) => format!("{comment}\n{existing}"),
        None => comment.to_string(),
    }
}

/// Put each column's description into its header tooltip.
pub fn apply_comment_tooltips(
    config: &mut sqlly_datatable::GridConfig,
    comments: &[Option<String>],
) {
    if comments.iter().all(Option::is_none) {
        return;
    }
    if config.column_overrides.len() < comments.len() {
        config
            .column_overrides
            .resize(comments.len(), sqlly_datatable::ColumnOverride::default());
    }
    for (index, comment) in comments.iter().enumerate() {
        let Some(comment) = comment else {
            continue;
        };
        let current = config.column_overrides[index].header_tooltip.take();
        config.column_overrides[index].header_tooltip =
            Some(tooltip_with_comment(comment, current.as_deref()));
    }
}

/// Paints every cell of one column (the transposed grid's Comment column)
/// in a dimmed color, so descriptions read as annotations, not data.
#[derive(Debug)]
pub struct MutedColumnStyler {
    column: String,
    color: sqlly_datatable::RgbaColor,
}

impl MutedColumnStyler {
    pub fn new(column: String, color: gpui::Hsla) -> Self {
        let rgba: gpui::Rgba = color.into();
        Self {
            column,
            color: sqlly_datatable::RgbaColor::new(rgba.r, rgba.g, rgba.b, rgba.a),
        }
    }
}

impl sqlly_datatable::CellTextStyler for MutedColumnStyler {
    fn styles_column(&self, column: &str) -> bool {
        column == self.column
    }

    fn spans(&self, column: &str, text: &str) -> Vec<sqlly_datatable::TextSpan> {
        if column != self.column || text.is_empty() {
            return Vec::new();
        }
        vec![sqlly_datatable::TextSpan::new(0..text.len(), self.color)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(schema: &str, table: &str, column: Option<&str>, comment: &str) -> ObjectCommentRow {
        ObjectCommentRow {
            schema: schema.into(),
            table: table.into(),
            column: column.map(str::to_string),
            comment: comment.into(),
        }
    }

    fn source(table: &[&str], column: &str) -> Option<ColumnSource> {
        Some(ColumnSource {
            table: table.iter().map(|s| s.to_string()).collect(),
            column: column.into(),
        })
    }

    #[test]
    fn chains_of_one_to_three_parts_name_a_table() {
        let chain = |parts: &[&str]| {
            SourceTable::from_chain(&parts.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(chain(&["Orders"]).unwrap().schema, None);
        assert_eq!(
            chain(&["Sales", "Orders"]).unwrap().schema.as_deref(),
            Some("Sales")
        );
        let three = chain(&["Shop", "Sales", "Orders"]).unwrap();
        assert_eq!(three.database.as_deref(), Some("Shop"));
        assert!(chain(&["srv", "db", "s", "t"]).is_none());
        assert!(chain(&[]).is_none());
    }

    /// The statement's spelling rarely matches the catalog's case; the
    /// lookup key and the column match both ignore it.
    #[test]
    fn comments_map_to_result_columns_ignoring_case() {
        let rows = vec![
            row("dbo", "Orders", None, "Customer orders"),
            row("dbo", "Orders", Some("Total"), "Gross amount incl. tax"),
            row("dbo", "Orders", Some("Id"), "Order number"),
        ];
        let table = SourceTable::from_chain(&["orders".to_string()]).unwrap();
        let comments = table_comments_from_rows(&rows, &table, DatabaseType::SqlServer);
        assert_eq!(comments.table.as_deref(), Some("Customer orders"));

        let sources = vec![
            source(&["ORDERS"], "total"),
            source(&["orders"], "ID"),
            None,
            source(&["orders"], "note"),
        ];
        let mut tables = HashMap::new();
        tables.insert(table.key(), Arc::new(comments));
        assert_eq!(
            column_comments_for(&sources, &tables),
            vec![
                Some("Gross amount incl. tax".to_string()),
                Some("Order number".to_string()),
                None,
                None,
            ]
        );
    }

    /// An unqualified name found in several schemas resolves to the
    /// engine's default schema, or to nothing when there is none.
    #[test]
    fn ambiguous_schema_prefers_the_engine_default() {
        let rows = vec![
            row("archive", "orders", Some("id"), "Old id"),
            row("public", "orders", Some("id"), "Order id"),
        ];
        let table = SourceTable::from_chain(&["orders".to_string()]).unwrap();
        let pg = table_comments_from_rows(&rows, &table, DatabaseType::Postgres);
        assert_eq!(pg.column("id"), Some("Order id"));
        let oracle = table_comments_from_rows(&rows, &table, DatabaseType::Oracle);
        assert_eq!(oracle, TableComments::default());
    }

    #[test]
    fn source_tables_are_distinct_by_folded_name() {
        let sources = vec![
            source(&["dbo", "Orders"], "a"),
            source(&["DBO", "orders"], "b"),
            source(&["dbo", "Lines"], "c"),
            None,
        ];
        let tables = source_tables(&sources);
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0].table, "Orders");
        assert_eq!(tables[1].table, "Lines");
    }

    #[test]
    fn muted_styler_covers_only_its_column() {
        use sqlly_datatable::CellTextStyler;
        let styler = MutedColumnStyler::new("Comment".into(), gpui::hsla(0.0, 0.0, 0.5, 1.0));
        assert!(styler.styles_column("Comment"));
        assert!(!styler.styles_column("Row 1"));
        assert_eq!(styler.spans("Comment", "Order id")[0].range, 0..8);
        assert!(styler.spans("Row 1", "x").is_empty());
    }

    /// The description leads the tooltip; the provenance line follows.
    #[test]
    fn description_joins_the_provenance_tooltip() {
        let mut config = sqlly_datatable::GridConfig::default();
        config.column_overrides.resize(2, Default::default());
        config.column_overrides[0].header_tooltip = Some("Source: o.Total".into());
        apply_comment_tooltips(
            &mut config,
            &[
                Some("Gross amount".into()),
                Some("Order number".into()),
                None,
            ],
        );
        assert_eq!(
            config.column_overrides[0].header_tooltip.as_deref(),
            Some("Gross amount\nSource: o.Total")
        );
        assert_eq!(
            config.column_overrides[1].header_tooltip.as_deref(),
            Some("Order number")
        );
        assert_eq!(config.column_overrides[2].header_tooltip, None);

        // No descriptions at all leaves the config untouched.
        let mut untouched = sqlly_datatable::GridConfig::default();
        apply_comment_tooltips(&mut untouched, &[None, None]);
        assert!(untouched.column_overrides.is_empty());
    }
}
