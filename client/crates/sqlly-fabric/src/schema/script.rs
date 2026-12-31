//! Statements a Fabric warehouse accepts: tables with precise types, keys as
//! `NOT ENFORCED`, `BIGINT IDENTITY` without a seed and `CLUSTER BY`, then
//! modules in the order they need each other, and rows as `INSERT`.
//!
//! <https://learn.microsoft.com/sql/t-sql/statements/create-table-azure-sql-data-warehouse?view=fabric>

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::catalog::{
    Catalog, CatalogPart, Column, ForeignKey, Key, Module, Protection, ProtectionKind, SqlType,
    Table, UnreadProblem,
};
use super::depends::module_order;
use super::token::{comment, literal, quote, quote_pair, tokens};

/// A row constructor takes at most 1,000 rows.
const ROWS_PER_INSERT: usize = 1_000;

/// Why a warehouse cannot have this type in a table; `None` when it can.
pub fn type_problem(ty: &SqlType) -> Option<&'static str> {
    match ty.name.as_str() {
        "bit" | "smallint" | "int" | "integer" | "bigint" | "float" | "real" | "date"
        | "uniqueidentifier" => None,
        "decimal" | "numeric" | "dec" => match ty.precision {
            Some(p) if p > 38 => Some("precision above 38"),
            _ => None,
        },
        "datetime2" | "time" => match ty.scale {
            Some(s) if s <= 6 => None,
            Some(_) => Some("more than 6 fractional digits"),
            None => Some("no precision given; a warehouse needs 0 to 6"),
        },
        "varchar" | "varbinary" => match ty.length {
            Some(-1) | Some(1..=8000) | None => None,
            Some(_) => Some("length above 8000"),
        },
        "char" => match ty.length {
            Some(1..=8000) | None => None,
            Some(_) => Some("length above 8000"),
        },
        _ => Some("not a warehouse data type"),
    }
}

/// The column's type, with its collation when that is not the warehouse's
/// own. A statement without it would give the column the warehouse's.
pub fn typed(column: &Column, collation: Option<&str>) -> String {
    let mut line = column.ty.render();
    if let Some(c) = &column.collation
        && collation.is_some_and(|own| !own.eq_ignore_ascii_case(c))
        && c.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        line.push_str(&format!(" COLLATE {c}"));
    }
    line
}

/// One column as it goes into `CREATE TABLE`.
fn column_line(column: &Column, collation: Option<&str>) -> String {
    let mut line = format!("    {} {}", quote(&column.name), typed(column, collation));
    if column.identity {
        line.push_str(" IDENTITY");
    }
    line.push_str(if column.nullable {
        " NULL"
    } else {
        " NOT NULL"
    });
    line
}

/// The collation most text columns have. Columns that differ from it are
/// scripted with their own.
pub fn common_collation(catalog: &Catalog) -> Option<String> {
    let mut counts: std::collections::BTreeMap<&str, usize> = Default::default();
    for c in catalog.tables.iter().flat_map(|t| &t.columns) {
        if let Some(name) = &c.collation {
            *counts.entry(name).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(name, _)| name.to_string())
}

/// `CREATE TABLE`, with a comment line above it for each column type a
/// warehouse would refuse.
pub fn create_table(table: &Table, collation: Option<&str>) -> String {
    let mut out = String::new();
    for c in &table.columns {
        if let Some(problem) = type_problem(&c.ty) {
            out.push_str(&format!(
                "-- WARNING: {} {}: {problem}.\n",
                comment(&quote(&c.name)),
                comment(&c.ty.render())
            ));
        }
        if c.identity && c.ty.name != "bigint" {
            out.push_str(&format!(
                "-- WARNING: {} is IDENTITY but not bigint; a warehouse accepts only bigint.\n",
                comment(&quote(&c.name))
            ));
        }
    }
    let lines: Vec<String> = table
        .columns
        .iter()
        .map(|c| column_line(c, collation))
        .collect();
    out.push_str(&format!(
        "CREATE TABLE {} (\n{}\n)",
        quote_pair(&table.schema, &table.name),
        lines.join(",\n")
    ));
    if !table.cluster_by.is_empty() {
        out.push_str(&format!(
            "\nWITH (CLUSTER BY ({}))",
            column_list(&table.cluster_by)
        ));
    }
    out.push(';');
    out
}

pub fn column_list(columns: &[String]) -> String {
    columns
        .iter()
        .map(|c| quote(c))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyKind {
    Primary,
    Unique,
    Foreign,
}

impl KeyKind {
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Primary => "PRIMARY KEY",
            Self::Unique => "UNIQUE",
            Self::Foreign => "FOREIGN KEY",
        }
    }
}

/// A key the catalog lists, but whose columns it did not give, so no script
/// can hold it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnscriptedKey {
    /// `schema.name`.
    pub table: String,
    pub name: String,
    pub kind: KeyKind,
}

impl UnscriptedKey {
    fn new(table: &Table, name: &str, kind: KeyKind) -> Self {
        Self {
            table: table.full_name(),
            name: name.to_string(),
            kind,
        }
    }

    /// In English, on one line, for scripts and the command line.
    pub fn message(&self) -> String {
        comment(&format!(
            "{} {} of {} is declared, but its columns could not be read. It is not scripted.",
            self.kind.keyword(),
            quote(&self.name),
            self.table
        ))
    }
}

impl Protection {
    /// `schema.table.column` or `schema.table`, for a list.
    pub fn place(&self) -> String {
        match &self.kind {
            ProtectionKind::Mask(column) => format!("{}.{}.{column}", self.schema, self.table),
            ProtectionKind::RowSecurity(_) => format!("{}.{}", self.schema, self.table),
        }
    }

    /// In English, on one line, for scripts and the command line.
    pub fn message(&self) -> String {
        comment(&match &self.kind {
            ProtectionKind::Mask(_) => format!(
                "{} is masked. The mask is not scripted or compared, so a table made from a script shows its values.",
                self.place()
            ),
            ProtectionKind::RowSecurity(policy) => format!(
                "{} has row-level security ({policy}). It is not scripted or compared, so a table made from a script shows every row.",
                self.place()
            ),
        })
    }
}

/// The declared keys that no script made from this catalog holds.
pub fn unscripted_keys(catalog: &Catalog) -> Vec<UnscriptedKey> {
    let mut out = Vec::new();
    for t in &catalog.tables {
        let keys = t
            .primary_key
            .iter()
            .map(|k| (k, KeyKind::Primary))
            .chain(t.uniques.iter().map(|k| (k, KeyKind::Unique)));
        for (k, kind) in keys {
            if !k.is_known() {
                out.push(UnscriptedKey::new(t, &k.name, kind));
            }
        }
        for f in t.foreign_keys.iter().filter(|f| !f.is_known()) {
            out.push(UnscriptedKey::new(t, &f.name, KeyKind::Foreign));
        }
    }
    out
}

/// `ALTER TABLE … ADD CONSTRAINT` for a primary or unique key, or a comment
/// when its columns are not known.
pub fn add_key(table: &Table, key: &Key, primary: bool) -> String {
    if !key.is_known() {
        let kind = if primary {
            KeyKind::Primary
        } else {
            KeyKind::Unique
        };
        let missing = UnscriptedKey::new(table, &key.name, kind);
        return format!("-- WARNING: {}", missing.message());
    }
    format!(
        "ALTER TABLE {} ADD CONSTRAINT {} {} NONCLUSTERED ({}) NOT ENFORCED;",
        quote_pair(&table.schema, &table.name),
        quote(&key.name),
        if primary { "PRIMARY KEY" } else { "UNIQUE" },
        column_list(&key.columns)
    )
}

pub fn add_foreign_key(table: &Table, key: &ForeignKey) -> String {
    if !key.is_known() {
        let missing = UnscriptedKey::new(table, &key.name, KeyKind::Foreign);
        return format!("-- WARNING: {}", missing.message());
    }
    let columns = if key.ref_columns.is_empty() {
        String::new()
    } else {
        format!(" ({})", column_list(&key.ref_columns))
    };
    format!(
        "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {}{columns} NOT ENFORCED;",
        quote_pair(&table.schema, &table.name),
        quote(&key.name),
        column_list(&key.columns),
        quote_pair(&key.ref_schema, &key.ref_table),
    )
}

/// The table's primary and unique keys.
pub fn key_statements(table: &Table) -> Vec<String> {
    let mut out: Vec<String> = table
        .primary_key
        .iter()
        .map(|k| add_key(table, k, true))
        .collect();
    out.extend(table.uniques.iter().map(|k| add_key(table, k, false)));
    out
}

/// The table, its keys and its foreign keys, one statement each.
pub fn table_statements(table: &Table, collation: Option<&str>) -> Vec<String> {
    let mut parts = vec![create_table(table, collation)];
    parts.extend(key_statements(table));
    parts.extend(table.foreign_keys.iter().map(|f| add_foreign_key(table, f)));
    parts
}

/// The table with its own keys and foreign keys.
pub fn table_script(table: &Table, collation: Option<&str>) -> String {
    table_statements(table, collation).join("\n")
}

/// A module's text with the module's own name in its header, and the name
/// the stored text had when that was another one. After a rename or a move to
/// another schema the text keeps the old name, and running it as it is could
/// change a different object.
pub fn module_text(module: &Module) -> Option<(String, Option<String>)> {
    let text = module.definition.as_deref()?.trim();
    let t = tokens(text);
    let header = t
        .iter()
        .position(|t| t.is_any(&["view", "function", "procedure", "proc", "trigger"]))
        .and_then(|at| {
            let (parts, next) = super::token::name_at(&t, at + 1)?;
            Some((parts, t[at + 1].start, t[next - 1].end))
        });
    let Some((parts, start, end)) = header else {
        return Some((text.to_string(), None));
    };
    let name = parts.last().map(String::as_str).unwrap_or_default();
    let schema = parts
        .len()
        .checked_sub(2)
        .and_then(|ix| parts.get(ix))
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("dbo");
    if name == module.name && schema == module.schema {
        return Some((text.to_string(), None));
    }
    let fixed = format!(
        "{}{}{}",
        &text[..start],
        quote_pair(&module.schema, &module.name),
        &text[end..]
    );
    let other =
        !name.eq_ignore_ascii_case(&module.name) || !schema.eq_ignore_ascii_case(&module.schema);
    Some((fixed, other.then(|| quote_pair(schema, name))))
}

/// Rows read for one table, every value already converted to text by
/// [`data_query`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableRows {
    pub schema: String,
    pub table: String,
    pub rows: Vec<Vec<Option<String>>>,
    /// The table has more rows than were read.
    pub cut_off: bool,
    pub error: Option<String>,
}

/// Whether a value may have been cut at the app's 8 KiB cell limit.
pub fn may_be_cut(cell: &str) -> bool {
    cell.len() > 8 * 1024 - 4
}

/// Reads `limit` rows and one more, so a cut-off can be told. Values come
/// back as text in the lossless style of each type.
pub fn data_query(table: &Table, limit: usize) -> String {
    let columns: Vec<String> = table
        .columns
        .iter()
        .map(|c| {
            let name = quote(&c.name);
            match c.ty.name.as_str() {
                "varbinary" | "binary" => format!("CONVERT(varchar(max), {name}, 1) AS {name}"),
                "float" | "real" => format!("CONVERT(varchar(60), {name}, 3) AS {name}"),
                "date" | "datetime2" | "time" => {
                    format!("CONVERT(varchar(40), {name}, 126) AS {name}")
                }
                "varchar" | "char" => name,
                _ => format!("CAST({name} AS varchar(60)) AS {name}"),
            }
        })
        .collect();
    format!(
        "SELECT TOP ({}) {}\nFROM {};",
        limit.saturating_add(1),
        columns.join(", "),
        quote_pair(&table.schema, &table.name)
    )
}

fn is_number(text: &str) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    digits.starts_with(|c: char| c.is_ascii_digit() || c == '.')
        && digits.chars().any(|c| c.is_ascii_digit())
        && digits
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '-' | '+'))
}

/// A value as a literal of the column's type. Text that does not look like
/// the type is quoted, so nothing in the data can become code.
pub fn value(ty: &SqlType, text: Option<&str>) -> String {
    let Some(text) = text else {
        return "NULL".to_string();
    };
    match ty.name.as_str() {
        "bit" | "smallint" | "int" | "bigint" | "decimal" | "numeric" | "float" | "real"
            if is_number(text) =>
        {
            text.to_string()
        }
        "varbinary" | "binary"
            if text
                .strip_prefix("0x")
                .is_some_and(|h| h.chars().all(|c| c.is_ascii_hexdigit())) =>
        {
            text.to_string()
        }
        _ => literal(text),
    }
}

pub fn insert_script(table: &Table, data: &TableRows) -> String {
    let target = quote_pair(&table.schema, &table.name);
    let mut out = String::new();
    if let Some(error) = &data.error {
        return format!(
            "-- Rows of {} not read: {}\n",
            comment(&target),
            comment(error)
        );
    }
    if data.cut_off {
        out.push_str(&format!(
            "-- WARNING: only the first {} rows of {}. The table has more.\n",
            data.rows.len(),
            comment(&target)
        ));
    }
    if data.rows.is_empty() {
        return format!("-- {} has no rows.\n", comment(&target));
    }
    let identity = table.columns.iter().any(|c| c.identity);
    if identity {
        out.push_str(&format!("SET IDENTITY_INSERT {target} ON;\n"));
    }
    let names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
    for chunk in data.rows.chunks(ROWS_PER_INSERT) {
        let rows: Vec<String> = chunk
            .iter()
            .map(|row| {
                let cells: Vec<String> = table
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(ix, c)| value(&c.ty, row.get(ix).and_then(|v| v.as_deref())))
                    .collect();
                format!("({})", cells.join(", "))
            })
            .collect();
        out.push_str(&format!(
            "INSERT INTO {target} ({}) VALUES\n{};\n",
            column_list(&names),
            rows.join(",\n")
        ));
    }
    if identity {
        out.push_str(&format!(
            "SET IDENTITY_INSERT {target} OFF;\nDBCC CHECKIDENT ({}, RESEED);\n",
            literal(&target)
        ));
    }
    out
}

/// What is missing from a read, as comment lines for the top of a script.
pub fn gap_comments(catalog: &Catalog) -> String {
    let mut out: String = catalog
        .unread
        .iter()
        .map(|u| match &u.problem {
            UnreadProblem::Failed(e) => format!(
                "-- WARNING: {} could not be read and are missing here: {}\n",
                u.part.label(),
                comment(e)
            ),
            UnreadProblem::CutOff => format!(
                "-- WARNING: {} were cut off at the read limit; this script is incomplete.\n",
                u.part.label()
            ),
        })
        .collect();
    for key in unscripted_keys(catalog) {
        out.push_str(&format!("-- WARNING: {}\n", key.message()));
    }
    for protection in &catalog.protections {
        out.push_str(&format!("-- WARNING: {}\n", protection.message()));
    }
    out
}

/// A script, and the declared keys it does not hold.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptResult {
    pub text: String,
    pub unscripted_keys: Vec<UnscriptedKey>,
}

/// [`full_script`] together with the declared keys missing from it.
pub fn script_catalog(catalog: &Catalog, data: &[TableRows]) -> ScriptResult {
    ScriptResult {
        text: full_script(catalog, data),
        unscripted_keys: unscripted_keys(catalog),
    }
}

/// Everything in the catalog as one script, in an order that runs.
pub fn full_script(catalog: &Catalog, data: &[TableRows]) -> String {
    let collation = common_collation(catalog);
    let collation = collation.as_deref();
    let mut out = gap_comments(catalog);
    if let Some(own) = collation {
        out.push_str(&format!(
            "-- Text columns have the collation {} unless one is given. In a warehouse with another collation, comparing and sorting differ.\n",
            comment(own)
        ));
    }
    let schemas: BTreeSet<&str> = catalog
        .tables
        .iter()
        .map(|t| t.schema.as_str())
        .chain(catalog.modules.iter().map(|m| m.schema.as_str()))
        .filter(|s| !s.eq_ignore_ascii_case("dbo"))
        .collect();
    for schema in schemas {
        out.push_str(&format!("CREATE SCHEMA {};\nGO\n", quote(schema)));
    }
    for table in &catalog.tables {
        out.push_str(&format!("{}\nGO\n", create_table(table, collation)));
    }
    for rows in data {
        if let Some(table) = catalog.table(&rows.schema, &rows.table) {
            out.push_str(&format!("{}GO\n", insert_script(table, rows)));
        }
    }
    for table in &catalog.tables {
        for statement in key_statements(table) {
            out.push_str(&format!("{statement}\nGO\n"));
        }
    }
    for table in &catalog.tables {
        for key in &table.foreign_keys {
            out.push_str(&format!("{}\nGO\n", add_foreign_key(table, key)));
        }
    }
    let (order, cycle) = module_order(catalog);
    if !cycle.is_empty() {
        out.push_str(&format!(
            "-- WARNING: these objects refer to each other, so one of them will fail until the rest exist: {}\n",
            comment(&cycle.join(", "))
        ));
    }
    for ix in order {
        let module = &catalog.modules[ix];
        out.push_str(&module_script(module));
        out.push_str("\nGO\n");
    }
    if !catalog.is_unread(CatalogPart::Columns) && catalog.tables.is_empty() {
        out.push_str("-- No tables.\n");
    }
    out
}

pub fn module_script(module: &Module) -> String {
    let name = comment(&quote_pair(&module.schema, &module.name));
    let Some((text, old)) = module_text(module) else {
        return format!(
            "-- WARNING: the definition of {} {name} could not be read: no permission, or too long.",
            module.kind.keyword()
        );
    };
    match old {
        Some(old) => format!(
            "-- WARNING: {name} was renamed; its stored text still had the name {}. The header is corrected here; check the rest of the text.\n{text}",
            comment(&old)
        ),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::super::catalog::ModuleKind;
    use super::super::parse::parse_script;
    use super::*;

    fn table() -> Table {
        parse_script(
            "CREATE TABLE dbo.Sale (Id bigint IDENTITY NOT NULL, Name varchar(20), At datetime2(6)) WITH (CLUSTER BY (At));
             ALTER TABLE dbo.Sale ADD CONSTRAINT PK_Sale PRIMARY KEY NONCLUSTERED (Id) NOT ENFORCED;
             ALTER TABLE dbo.Sale ADD CONSTRAINT FK_S FOREIGN KEY (Name) REFERENCES dbo.N (Name) NOT ENFORCED;",
        )
        .catalog
        .tables
        .remove(0)
    }

    #[test]
    fn a_script_names_the_masks_and_row_security_it_leaves_out() {
        let row = |cells: [&str; 4]| cells.iter().map(|c| Some(c.to_string())).collect();
        let mut c = Catalog::default();
        c.apply(
            CatalogPart::Protection,
            Ok(vec![
                row(["dbo", "customers", "MASK", "email"]),
                row(["dbo", "orders", "ROWS", "orders_filter"]),
            ]),
        );
        let sql = full_script(&c, &[]);
        assert!(sql.contains("-- WARNING: dbo.customers.email is masked."));
        assert!(sql.contains("-- WARNING: dbo.orders has row-level security (orders_filter)."));
    }

    #[test]
    fn a_table_is_scripted_the_way_a_warehouse_takes_it() {
        let sql = table_script(&table(), None);
        assert_eq!(
            sql,
            "CREATE TABLE [dbo].[Sale] (\n    [Id] bigint IDENTITY NOT NULL,\n    [Name] varchar(20) NULL,\n    [At] datetime2(6) NULL\n)\nWITH (CLUSTER BY ([At]));\n\
             ALTER TABLE [dbo].[Sale] ADD CONSTRAINT [PK_Sale] PRIMARY KEY NONCLUSTERED ([Id]) NOT ENFORCED;\n\
             ALTER TABLE [dbo].[Sale] ADD CONSTRAINT [FK_S] FOREIGN KEY ([Name]) REFERENCES [dbo].[N] ([Name]) NOT ENFORCED;"
        );
    }

    #[test]
    fn a_script_reads_back_as_the_same_table() {
        let t = table();
        assert_eq!(parse_script(&table_script(&t, None)).catalog.tables, [t]);
    }

    #[test]
    fn a_refused_type_is_called_out() {
        let mut t = table();
        t.columns[1].ty = SqlType::sized("nvarchar", 10);
        assert!(create_table(&t, None).starts_with("-- WARNING: [Name] nvarchar(10)"));
        assert!(type_problem(&SqlType::fractional("datetime2", 7)).is_some());
        assert!(type_problem(&SqlType::plain("datetime2")).is_some());
        assert!(type_problem(&SqlType::sized("varchar", -1)).is_none());
        assert!(type_problem(&SqlType::sized("char", -1)).is_some());
    }

    #[test]
    fn values_cannot_become_code() {
        let int = SqlType::plain("int");
        assert_eq!(value(&int, Some("-5")), "-5");
        assert_eq!(value(&int, Some("1; DROP TABLE x")), "'1; DROP TABLE x'");
        assert_eq!(value(&SqlType::sized("varbinary", 8), Some("0x1F")), "0x1F");
        assert_eq!(value(&SqlType::sized("varchar", 9), Some("007")), "'007'");
        assert_eq!(value(&int, None), "NULL");
    }

    #[test]
    fn identity_rows_reseed_and_a_cut_off_is_stated() {
        let rows = TableRows {
            schema: "dbo".into(),
            table: "Sale".into(),
            rows: vec![vec![Some("1".into()), Some("a'b".into()), None]; 1001],
            cut_off: true,
            error: None,
        };
        let sql = insert_script(&table(), &rows);
        assert!(sql.starts_with("-- WARNING: only the first 1001 rows"));
        assert_eq!(
            sql.matches("INSERT INTO").count(),
            2,
            "1,000 rows a statement"
        );
        assert!(sql.contains("(1, 'a''b', NULL)"));
        assert!(sql.ends_with("DBCC CHECKIDENT ('[dbo].[Sale]', RESEED);\n"));
    }

    #[test]
    fn a_renamed_view_is_flagged() {
        let mut m = Module {
            kind: ModuleKind::View,
            schema: "dbo".into(),
            name: "New".into(),
            definition: Some("CREATE VIEW [dbo].[Old] AS SELECT 1 AS a".into()),
        };
        let script = module_script(&m);
        assert!(script.starts_with("-- WARNING: [dbo].[New] was renamed"));
        assert!(
            script.ends_with("\nCREATE VIEW [dbo].[New] AS SELECT 1 AS a"),
            "running it must not touch dbo.Old: {script}"
        );
        m.schema = "sales".into();
        m.name = "Old".into();
        assert!(module_script(&m).contains("CREATE VIEW [sales].[Old]"));
        m.schema = "dbo".into();
        m.name = "old".into();
        assert!(module_script(&m).starts_with("CREATE VIEW"));
        m.definition = None;
        assert!(module_script(&m).contains("could not be read"));
    }

    #[test]
    fn a_key_without_columns_is_named_not_dropped() {
        let mut t = table();
        t.primary_key.as_mut().unwrap().columns.clear();
        t.foreign_keys[0].ref_columns = vec![String::new()];
        let mut c = Catalog::default();
        c.tables.push(t);
        let r = script_catalog(&c, &[]);
        let names: Vec<&str> = r.unscripted_keys.iter().map(|k| k.name.as_str()).collect();
        assert_eq!(names, ["PK_Sale", "FK_S"]);
        assert!(
            r.text
                .contains("-- WARNING: PRIMARY KEY [PK_Sale] of dbo.Sale")
        );
        assert!(!r.text.contains("ADD CONSTRAINT"), "{}", r.text);
        c.tables[0] = table();
        assert!(script_catalog(&c, &[]).unscripted_keys.is_empty());
    }

    #[test]
    fn missing_parts_are_stated_at_the_top() {
        let mut c = Catalog::default();
        c.apply(CatalogPart::Modules, Err("denied\nDROP TABLE x".into()));
        let sql = full_script(&c, &[]);
        assert!(sql.starts_with("-- WARNING: modules could not be read"));
        assert!(!sql.contains("\nDROP"));
    }
}
