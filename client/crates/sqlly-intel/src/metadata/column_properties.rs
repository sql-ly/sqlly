//! What SQL Server takes away from a column when `ALTER COLUMN` does not
//! repeat it: its mask, `SPARSE`, its alias type and its collation. Every
//! place that writes such a statement asks here first.

use sqlly_core::CellValue;

use super::{escape_literal, quote_name};

/// The columns of one table, or of every table of the database.
///
/// `sys.columns` has no `is_masked` before SQL Server 2016, and naming a
/// missing column would fail the whole query. Inside the subquery the name
/// means the one of `sys.columns` where there is one, and else the NULL of
/// `absent`.
pub fn column_properties_sql(table: Option<(&str, &str)>) -> String {
    let own = |name: &str| {
        format!(
            "CONVERT(int, (SELECT {name} FROM sys.columns m WHERE m.object_id = c.object_id AND m.column_id = c.column_id)) AS {name}"
        )
    };
    let only = table.map_or_else(String::new, |(schema, name)| {
        let object = format!("{}.{}", quote_name(schema), quote_name(name));
        format!(
            " AND c.object_id = OBJECT_ID(N'{}')",
            escape_literal(&object)
        )
    });
    format!(
        "SELECT SCHEMA_NAME(o.schema_id) AS schema_name, o.name AS object_name, c.name AS column_name, \
         {}, {}, \
         CONVERT(int, SERVERPROPERTY('EngineEdition')) AS engine_edition, \
         CONVERT(int, PARSENAME(CONVERT(nvarchar(128), SERVERPROPERTY('ProductVersion')), 4)) AS major_version, \
         c.collation_name, CONVERT(nvarchar(128), DATABASEPROPERTYEX(DB_NAME(), 'Collation')) AS database_collation, \
         CASE WHEN t.is_user_defined = 1 THEN SCHEMA_NAME(t.schema_id) END AS type_schema, \
         CASE WHEN t.is_user_defined = 1 THEN t.name END AS type_name, \
         CASE WHEN t.user_type_id IS NULL THEN 1 ELSE 0 END AS type_hidden, \
         CASE WHEN c.xml_collection_id <> 0 THEN 1 ELSE 0 END AS has_xml_schema \
         FROM sys.columns c JOIN sys.objects o ON o.object_id = c.object_id \
         LEFT JOIN sys.types t ON t.user_type_id = c.user_type_id \
         CROSS JOIN (SELECT CONVERT(bit, NULL) AS is_masked, CONVERT(bit, NULL) AS is_sparse) absent \
         WHERE o.type = 'U'{only}",
        own("is_masked"),
        own("is_sparse"),
    )
}

/// A property of a column that `ALTER COLUMN` removes unless it is repeated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LostProperty {
    Masked,
    Sparse,
    /// It could not be read whether there is one.
    Unknown,
}

/// One row of [`column_properties_sql`]. The default is a column nothing is
/// known about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnProperties {
    pub schema: String,
    pub table: String,
    pub column: String,
    pub masked: Option<bool>,
    pub sparse: Option<bool>,
    /// Set where it is not known to be the database's default.
    pub collation: Option<String>,
    /// The column's alias type, quoted and with its schema.
    pub alias_type: Option<String>,
    /// The login cannot see the column's own type.
    pub type_hidden: bool,
    /// An `xml` column bound to an XML schema collection.
    pub has_xml_schema: bool,
}

impl ColumnProperties {
    pub fn from_row(row: &[CellValue]) -> Option<Self> {
        let text = |at: usize| match row.get(at) {
            Some(CellValue::String(text)) if !text.is_empty() => Some(text.clone()),
            _ => None,
        };
        let number = |at: usize| match row.get(at) {
            Some(CellValue::I64(n)) => Some(*n),
            Some(CellValue::Bool(b)) => Some(i64::from(*b)),
            Some(CellValue::String(text)) => text.trim().parse().ok(),
            _ => None,
        };
        // Azure SQL Database (edition 5) and the other services call
        // themselves version 12 and are newer than that.
        let boxed = number(5).is_some_and(|edition| (1..=4).contains(&edition));
        let older_than =
            |version: i64| boxed && number(6).is_some_and(|major| major > 0 && major < version);
        let flag = |at: usize, since: i64| match number(at) {
            Some(n) => Some(n != 0),
            None => older_than(since).then_some(false),
        };
        let collation =
            text(7).filter(|own| text(8).is_none_or(|default| !own.eq_ignore_ascii_case(&default)));
        Some(Self {
            schema: text(0)?,
            table: text(1)?,
            column: text(2)?,
            masked: flag(3, 13),
            sparse: flag(4, 10),
            collation,
            alias_type: text(9)
                .zip(text(10))
                .map(|(schema, name)| format!("{}.{}", quote_name(&schema), quote_name(&name))),
            type_hidden: number(11) != Some(0),
            has_xml_schema: number(12) != Some(0),
        })
    }

    pub fn lost(&self) -> Option<LostProperty> {
        match (self.masked, self.sparse) {
            (Some(true), _) => Some(LostProperty::Masked),
            (_, Some(true)) => Some(LostProperty::Sparse),
            (Some(false), Some(false)) => None,
            _ => Some(LostProperty::Unknown),
        }
    }
}

/// What a change of `column` would take away. `rows` answers
/// [`column_properties_sql`] for its table and is `None` if that failed. A
/// column the answer does not list is one nothing is known about.
pub fn lost_property(rows: Option<&[Vec<CellValue>]>, column: &str) -> Option<LostProperty> {
    rows.unwrap_or_default()
        .iter()
        .filter_map(|row| ColumnProperties::from_row(row))
        .find(|found| found.column == column)
        .unwrap_or_default()
        .lost()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(masked: CellValue, sparse: CellValue, edition: i64, major: i64) -> Vec<CellValue> {
        let s = |text: &str| CellValue::String(text.into());
        vec![
            s("dbo"),
            s("People"),
            s("Phone"),
            masked,
            sparse,
            CellValue::I64(edition),
            CellValue::I64(major),
            s("Latin1_General_BIN2"),
            s("SQL_Latin1_General_CP1_CI_AS"),
            s("hr"),
            s("Phone]No"),
            CellValue::I64(0),
            CellValue::I64(0),
        ]
    }

    fn lost(
        masked: CellValue,
        sparse: CellValue,
        edition: i64,
        major: i64,
    ) -> Option<LostProperty> {
        lost_property(Some(&[row(masked, sparse, edition, major)]), "Phone")
    }

    #[test]
    fn the_query_names_the_table_safely() {
        let sql = column_properties_sql(Some(("dbo", "O'Brien]s")));
        assert!(
            sql.ends_with("WHERE o.type = 'U' AND c.object_id = OBJECT_ID(N'[dbo].[O''Brien]]s]')"),
            "{sql}"
        );
        assert!(column_properties_sql(None).ends_with("WHERE o.type = 'U'"));
        // Never with a prefix: that would fail where the column is missing.
        assert!(
            sql.contains("(SELECT is_masked FROM sys.columns m "),
            "{sql}"
        );
        assert!(!sql.contains(".is_masked"), "{sql}");
    }

    #[test]
    fn a_mask_and_sparse_are_found() {
        let (yes, no) = (CellValue::I64(1), CellValue::I64(0));
        assert_eq!(lost(no.clone(), no.clone(), 3, 16), None);
        assert_eq!(
            lost(yes.clone(), no.clone(), 3, 16),
            Some(LostProperty::Masked)
        );
        assert_eq!(lost(no, yes, 3, 16), Some(LostProperty::Sparse));
        assert_eq!(
            lost(CellValue::Bool(true), CellValue::Bool(true), 5, 12),
            Some(LostProperty::Masked)
        );
    }

    #[test]
    fn only_a_server_older_than_masking_counts_as_unmasked_without_an_answer() {
        let no = CellValue::I64(0);
        assert_eq!(lost(CellValue::Null, no.clone(), 3, 12), None);
        assert_eq!(lost(CellValue::Null, CellValue::Null, 2, 9), None);
        // SQL Server 2016, Azure SQL Database, Synapse and Fabric.
        for (edition, major) in [(3, 13), (5, 12), (6, 10), (11, 12)] {
            assert_eq!(
                lost(CellValue::Null, no.clone(), edition, major),
                Some(LostProperty::Unknown),
                "{edition} {major}"
            );
        }
    }

    #[test]
    fn a_failed_query_and_a_missing_column_are_not_unmasked() {
        assert_eq!(lost_property(None, "Phone"), Some(LostProperty::Unknown));
        let rows = [row(CellValue::I64(0), CellValue::I64(0), 3, 16)];
        assert_eq!(lost_property(Some(&rows), "Phone"), None);
        assert_eq!(
            lost_property(Some(&rows), "Email"),
            Some(LostProperty::Unknown)
        );
        assert_eq!(
            lost_property(Some(&[]), "Phone"),
            Some(LostProperty::Unknown)
        );
    }

    #[test]
    fn the_type_and_an_own_collation_are_read() {
        let mut cells = row(CellValue::I64(0), CellValue::I64(0), 3, 16);
        let found = ColumnProperties::from_row(&cells).unwrap();
        assert_eq!(found.alias_type.as_deref(), Some("[hr].[Phone]]No]"));
        assert_eq!(found.collation.as_deref(), Some("Latin1_General_BIN2"));
        assert!(!found.type_hidden && !found.has_xml_schema);

        cells[8] = CellValue::String("latin1_general_bin2".into());
        cells[9] = CellValue::Null;
        cells[10] = CellValue::Null;
        cells[11] = CellValue::I64(1);
        let found = ColumnProperties::from_row(&cells).unwrap();
        assert_eq!(found.alias_type, None);
        assert_eq!(found.collation, None);
        assert!(found.type_hidden);
    }
}
