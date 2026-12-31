//! The schema of one database, read from catalog views or from a script.

use serde::{Deserialize, Serialize};

/// Rows asked for per catalog read. A read that fills this is reported as
/// cut off, never as complete.
pub const CATALOG_ROW_CAP: usize = 50_000;

/// A data type as declared. `length` is what the declaration says: bytes for
/// `varchar`, characters for `nvarchar`, `-1` for `max`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SqlType {
    pub name: String,
    pub length: Option<i32>,
    pub precision: Option<u8>,
    pub scale: Option<u8>,
}

impl SqlType {
    pub fn plain(name: &str) -> Self {
        Self {
            name: name.to_ascii_lowercase(),
            ..Self::default()
        }
    }

    pub fn sized(name: &str, length: i32) -> Self {
        Self {
            length: Some(length),
            ..Self::plain(name)
        }
    }

    pub fn decimal(precision: u8, scale: u8) -> Self {
        Self {
            precision: Some(precision),
            scale: Some(scale),
            ..Self::plain("decimal")
        }
    }

    /// `datetime2(n)` or `time(n)`.
    pub fn fractional(name: &str, scale: u8) -> Self {
        Self {
            scale: Some(scale),
            ..Self::plain(name)
        }
    }

    /// From a `sys.columns` row, where `max_length` counts bytes.
    pub fn from_catalog(name: &str, max_length: i64, precision: i64, scale: i64) -> Self {
        let name = name.to_ascii_lowercase();
        let small = |n: i64| u8::try_from(n).ok();
        let length = i32::try_from(max_length).ok();
        match name.as_str() {
            "char" | "varchar" | "binary" | "varbinary" => Self {
                length,
                ..Self::plain(&name)
            },
            "nchar" | "nvarchar" => Self {
                length: length.map(|n| if n < 0 { n } else { n / 2 }),
                ..Self::plain(&name)
            },
            "decimal" | "numeric" => Self {
                precision: small(precision),
                scale: small(scale),
                ..Self::plain(&name)
            },
            "datetime2" | "datetimeoffset" | "time" => Self {
                scale: small(scale),
                ..Self::plain(&name)
            },
            _ => Self::plain(&name),
        }
    }

    pub fn is_max(&self) -> bool {
        self.length == Some(-1)
    }

    /// The type as written in a statement.
    pub fn render(&self) -> String {
        if self.is_max() {
            return format!("{}(max)", self.name);
        }
        match (self.length, self.precision, self.scale) {
            (Some(n), _, _) => format!("{}({n})", self.name),
            (None, Some(p), Some(s)) => format!("{}({p},{s})", self.name),
            (None, Some(p), None) => format!("{}({p})", self.name),
            (None, None, Some(s)) => format!("{}({s})", self.name),
            (None, None, None) => self.name.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub ty: SqlType,
    pub nullable: bool,
    pub identity: bool,
    /// Seed and increment; a warehouse has none.
    pub identity_seed: Option<(i64, i64)>,
    pub computed: Option<String>,
    pub default: Option<String>,
    pub collation: Option<String>,
    /// Column options a warehouse does not take, as keywords (`SPARSE`, …).
    pub options: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub name: String,
    /// Empty, or with an empty name, when the catalog lists the key but not
    /// all its columns: see [`Key::is_known`].
    pub columns: Vec<String>,
}

impl Key {
    /// Every column of the key was read. A key that is not known must not be
    /// scripted, compared or checked as if it were whole.
    pub fn is_known(&self) -> bool {
        !self.columns.is_empty() && self.columns.iter().all(|c| !c.is_empty())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

impl ForeignKey {
    /// Like [`Key::is_known`], for both sides. No parent columns at all is
    /// fine: a script may leave them to the parent's primary key.
    pub fn is_known(&self) -> bool {
        !self.columns.is_empty()
            && !self.ref_table.is_empty()
            && self
                .columns
                .iter()
                .chain(&self.ref_columns)
                .all(|c| !c.is_empty())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    pub schema: String,
    pub name: String,
    pub columns: Vec<Column>,
    pub primary_key: Option<Key>,
    pub uniques: Vec<Key>,
    pub foreign_keys: Vec<ForeignKey>,
    pub cluster_by: Vec<String>,
    /// `CHECK` constraints, from scripts only.
    pub checks: Vec<String>,
    /// Table options a warehouse does not take, as keywords.
    pub options: Vec<String>,
}

impl Table {
    pub fn full_name(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    pub fn column(&self, name: &str) -> Option<&Column> {
        // Names are case sensitive under a warehouse's default collation.
        self.columns.iter().find(|c| c.name == name).or_else(|| {
            self.columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(name))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ModuleKind {
    View,
    Function,
    Procedure,
    Trigger,
}

impl ModuleKind {
    pub fn keyword(self) -> &'static str {
        match self {
            Self::View => "VIEW",
            Self::Function => "FUNCTION",
            Self::Procedure => "PROCEDURE",
            Self::Trigger => "TRIGGER",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Module {
    pub kind: ModuleKind,
    pub schema: String,
    pub name: String,
    /// `None` when the account may not read it, or it is too long to read.
    pub definition: Option<String>,
}

impl Module {
    pub fn full_name(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }
}

/// Something in a script that is neither a table nor a module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtherObject {
    /// `SEQUENCE`, `SYNONYM`, `INDEX`, …
    pub kind: String,
    pub name: String,
}

/// A part of the schema that is missing from a [`Catalog`], and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unread {
    pub part: CatalogPart,
    pub problem: UnreadProblem,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnreadProblem {
    Failed(String),
    /// The read stopped at [`CATALOG_ROW_CAP`] rows.
    CutOff,
}

/// What hides rows or values of a table from some readers. Read so it can be
/// named: scripts do not create it and a comparison does not compare it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Protection {
    pub schema: String,
    pub table: String,
    pub kind: ProtectionKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProtectionKind {
    /// A masked column.
    Mask(String),
    /// A security policy with a predicate on the table.
    RowSecurity(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub tables: Vec<Table>,
    pub modules: Vec<Module>,
    pub others: Vec<OtherObject>,
    /// Reference rows of `sys.sql_expression_dependencies`:
    /// (from, to), both `schema.name`.
    pub catalog_references: Vec<(String, String)>,
    pub unread: Vec<Unread>,
    #[serde(default)]
    pub protections: Vec<Protection>,
    /// The script held statements about tables, or about modules, that were
    /// not read. An object or column missing here can still exist.
    #[serde(default)]
    pub skipped_tables: bool,
    #[serde(default)]
    pub skipped_modules: bool,
}

/// One catalog read. Each is a statement of its own, so one refusal leaves
/// the others standing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CatalogPart {
    Columns,
    Keys,
    ForeignKeys,
    Clustering,
    Modules,
    References,
    Protection,
}

/// The app cuts text cells at 8 KiB, so definitions are read in pieces that
/// fit whatever the characters. A longer definition is reported as unread
/// rather than scripted without its end.
const PIECE_CHARS: usize = 2_600;
const DEFINITION_PIECES: usize = 12;

type Row = Vec<Option<String>>;

fn text(row: &Row, ix: usize) -> String {
    row.get(ix).cloned().flatten().unwrap_or_default()
}

fn number(row: &Row, ix: usize) -> i64 {
    text(row, ix).parse().unwrap_or(0)
}

fn flag(row: &Row, ix: usize) -> bool {
    matches!(text(row, ix).to_ascii_lowercase().as_str(), "1" | "true")
}

/// The pieces from column 4 on, when together they are as long as column 3
/// says (in UTF-16 units, as SQL Server counts).
fn whole_definition(row: &Row) -> Option<String> {
    let length = text(row, 3).parse::<usize>().ok()?;
    let joined: String = row.iter().skip(4).flatten().map(String::as_str).collect();
    (length > 0 && joined.encode_utf16().count() == length).then_some(joined)
}

impl CatalogPart {
    pub const ALL: [CatalogPart; 7] = [
        Self::Columns,
        Self::Keys,
        Self::ForeignKeys,
        Self::Clustering,
        Self::Modules,
        Self::References,
        Self::Protection,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Columns => "columns",
            Self::Keys => "keys",
            Self::ForeignKeys => "foreign_keys",
            Self::Clustering => "clustering",
            Self::Modules => "modules",
            Self::References => "references",
            Self::Protection => "column masks and row-level security",
        }
    }

    /// One read-only statement with one result set. No `FOR XML`, which a
    /// warehouse refuses.
    pub fn sql(self) -> String {
        if self == Self::Modules {
            let pieces: Vec<String> = (0..DEFINITION_PIECES)
                .map(|n| {
                    format!(
                        "SUBSTRING(m.definition, {}, {PIECE_CHARS})",
                        n * PIECE_CHARS + 1
                    )
                })
                .collect();
            return format!(
                "SELECT s.name, o.name, o.type, LEN(m.definition + N'x') - 1, {}\n\
                 FROM sys.objects AS o\n\
                 JOIN sys.schemas AS s ON s.schema_id = o.schema_id\n\
                 LEFT JOIN sys.sql_modules AS m ON m.object_id = o.object_id\n\
                 WHERE o.type IN ('V', 'P', 'FN', 'IF', 'TF') AND o.is_ms_shipped = 0\n\
                 AND s.name NOT IN ('sys', 'queryinsights', 'INFORMATION_SCHEMA')\n\
                 ORDER BY s.name, o.name;",
                pieces.join(", ")
            );
        }
        self.fixed_sql().to_string()
    }

    fn fixed_sql(self) -> &'static str {
        match self {
            Self::Columns => {
                "SELECT s.name, t.name, c.name, ty.name, c.max_length, c.precision, c.scale, c.is_nullable, c.is_identity, c.collation_name\n\
                 FROM sys.tables AS t\n\
                 JOIN sys.schemas AS s ON s.schema_id = t.schema_id\n\
                 JOIN sys.columns AS c ON c.object_id = t.object_id\n\
                 JOIN sys.types AS ty ON ty.user_type_id = c.user_type_id\n\
                 WHERE t.is_ms_shipped = 0\n\
                 ORDER BY s.name, t.name, c.column_id;"
            }
            Self::Keys => {
                // Outer joins: a key without readable columns still gives a
                // row, so it is reported instead of left out.
                "SELECT s.name, t.name, k.name, k.type, c.name, ic.key_ordinal\n\
                 FROM sys.key_constraints AS k\n\
                 JOIN sys.tables AS t ON t.object_id = k.parent_object_id\n\
                 JOIN sys.schemas AS s ON s.schema_id = t.schema_id\n\
                 LEFT JOIN sys.index_columns AS ic ON ic.object_id = k.parent_object_id AND ic.index_id = k.unique_index_id\n\
                 LEFT JOIN sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id\n\
                 ORDER BY s.name, t.name, k.name, ic.key_ordinal;"
            }
            Self::ForeignKeys => {
                "SELECT s.name, t.name, f.name, pc.name, rs.name, rt.name, rc.name\n\
                 FROM sys.foreign_keys AS f\n\
                 LEFT JOIN sys.foreign_key_columns AS fc ON fc.constraint_object_id = f.object_id\n\
                 JOIN sys.tables AS t ON t.object_id = f.parent_object_id\n\
                 JOIN sys.schemas AS s ON s.schema_id = t.schema_id\n\
                 LEFT JOIN sys.columns AS pc ON pc.object_id = fc.parent_object_id AND pc.column_id = fc.parent_column_id\n\
                 LEFT JOIN sys.tables AS rt ON rt.object_id = f.referenced_object_id\n\
                 LEFT JOIN sys.schemas AS rs ON rs.schema_id = rt.schema_id\n\
                 LEFT JOIN sys.columns AS rc ON rc.object_id = fc.referenced_object_id AND rc.column_id = fc.referenced_column_id\n\
                 ORDER BY s.name, t.name, f.name, fc.constraint_column_id;"
            }
            Self::Clustering => {
                "SELECT s.name, t.name, c.name\n\
                 FROM sys.tables AS t\n\
                 JOIN sys.schemas AS s ON s.schema_id = t.schema_id\n\
                 JOIN sys.columns AS c ON c.object_id = t.object_id\n\
                 JOIN sys.index_columns AS ic ON ic.object_id = c.object_id AND ic.column_id = c.column_id\n\
                 WHERE ic.data_clustering_ordinal > 0\n\
                 ORDER BY s.name, t.name, ic.data_clustering_ordinal;"
            }
            Self::Modules => "",
            Self::References => {
                "SELECT DISTINCT s.name, o.name, d.referenced_schema_name, d.referenced_entity_name\n\
                 FROM sys.sql_expression_dependencies AS d\n\
                 JOIN sys.objects AS o ON o.object_id = d.referencing_id\n\
                 JOIN sys.schemas AS s ON s.schema_id = o.schema_id\n\
                 WHERE d.referenced_entity_name IS NOT NULL AND o.is_ms_shipped = 0;"
            }
            Self::Protection => {
                "SELECT s.name, t.name, 'MASK' AS kind, c.name AS item\n\
                 FROM sys.masked_columns AS c\n\
                 JOIN sys.tables AS t ON t.object_id = c.object_id\n\
                 JOIN sys.schemas AS s ON s.schema_id = t.schema_id\n\
                 WHERE c.is_masked = 1\n\
                 UNION\n\
                 SELECT s.name, t.name, 'ROWS', p.name\n\
                 FROM sys.security_predicates AS f\n\
                 JOIN sys.security_policies AS p ON p.object_id = f.object_id\n\
                 JOIN sys.tables AS t ON t.object_id = f.target_object_id\n\
                 JOIN sys.schemas AS s ON s.schema_id = t.schema_id;"
            }
        }
    }
}

impl Catalog {
    fn table_index(&self, schema: &str, name: &str) -> Option<usize> {
        self.exact_index(schema, name).or_else(|| {
            self.tables.iter().position(|t| {
                t.schema.eq_ignore_ascii_case(schema) && t.name.eq_ignore_ascii_case(name)
            })
        })
    }

    /// The last table first: catalog rows arrive grouped by table.
    fn exact_index(&self, schema: &str, name: &str) -> Option<usize> {
        self.tables
            .iter()
            .rposition(|t| t.schema == schema && t.name == name)
    }

    /// The table of that name; one that differs only in letter case when
    /// there is no exact match.
    pub fn table(&self, schema: &str, name: &str) -> Option<&Table> {
        self.table_index(schema, name).map(|ix| &self.tables[ix])
    }

    pub fn table_mut(&mut self, schema: &str, name: &str) -> Option<&mut Table> {
        self.table_index(schema, name)
            .map(|ix| &mut self.tables[ix])
    }

    pub fn has_object(&self, schema: &str, name: &str) -> bool {
        self.table(schema, name).is_some()
            || self
                .modules
                .iter()
                .any(|m| m.schema.eq_ignore_ascii_case(schema) && m.name.eq_ignore_ascii_case(name))
    }

    pub fn is_unread(&self, part: CatalogPart) -> bool {
        self.unread.iter().any(|u| u.part == part)
    }

    /// Adds the rows of one read. `Columns` must come first: the others
    /// attach to its tables. A failed read is recorded, not dropped.
    pub fn apply(&mut self, part: CatalogPart, rows: Result<Vec<Row>, String>) {
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                self.unread.push(Unread {
                    part,
                    problem: UnreadProblem::Failed(error),
                });
                return;
            }
        };
        if rows.len() >= CATALOG_ROW_CAP {
            self.unread.push(Unread {
                part,
                problem: UnreadProblem::CutOff,
            });
        }
        for row in &rows {
            self.apply_row(part, row);
        }
    }

    fn apply_row(&mut self, part: CatalogPart, row: &Row) {
        let (schema, name) = (text(row, 0), text(row, 1));
        match part {
            CatalogPart::Columns => {
                if self.exact_index(&schema, &name).is_none() {
                    self.tables.push(Table {
                        schema: schema.clone(),
                        name: name.clone(),
                        ..Table::default()
                    });
                }
                let column = Column {
                    name: text(row, 2),
                    ty: SqlType::from_catalog(
                        &text(row, 3),
                        number(row, 4),
                        number(row, 5),
                        number(row, 6),
                    ),
                    nullable: flag(row, 7),
                    identity: flag(row, 8),
                    collation: row.get(9).cloned().flatten(),
                    ..Column::default()
                };
                if let Some(table) = self.table_mut(&schema, &name) {
                    table.columns.push(column);
                }
            }
            CatalogPart::Keys => {
                let (key, primary) = (text(row, 2), text(row, 3).trim() == "PK");
                // Without a place in the key the order is not known.
                let column = if row.len() < 6 || number(row, 5) > 0 {
                    text(row, 4)
                } else {
                    String::new()
                };
                let Some(table) = self.table_mut(&schema, &name) else {
                    return;
                };
                if primary {
                    let pk = table.primary_key.get_or_insert_with(|| Key {
                        name: key,
                        columns: Vec::new(),
                    });
                    pk.columns.push(column);
                } else if let Some(k) = table.uniques.iter_mut().find(|k| k.name == key) {
                    k.columns.push(column);
                } else {
                    table.uniques.push(Key {
                        name: key,
                        columns: vec![column],
                    });
                }
            }
            CatalogPart::ForeignKeys => {
                let key = text(row, 2);
                let Some(table) = self.table_mut(&schema, &name) else {
                    return;
                };
                if !table.foreign_keys.iter().any(|f| f.name == key) {
                    table.foreign_keys.push(ForeignKey {
                        name: key.clone(),
                        ref_schema: text(row, 4),
                        ref_table: text(row, 5),
                        ..ForeignKey::default()
                    });
                }
                if let Some(f) = table.foreign_keys.iter_mut().find(|f| f.name == key) {
                    f.columns.push(text(row, 3));
                    f.ref_columns.push(text(row, 6));
                }
            }
            CatalogPart::Clustering => {
                if let Some(table) = self.table_mut(&schema, &name) {
                    table.cluster_by.push(text(row, 2));
                }
            }
            CatalogPart::Modules => {
                let kind = match text(row, 2).trim() {
                    "V" => ModuleKind::View,
                    "P" => ModuleKind::Procedure,
                    _ => ModuleKind::Function,
                };
                self.modules.push(Module {
                    kind,
                    schema,
                    name,
                    definition: whole_definition(row),
                });
            }
            CatalogPart::References => {
                let to_schema = match text(row, 2) {
                    s if s.is_empty() => "dbo".to_string(),
                    s => s,
                };
                self.catalog_references.push((
                    format!("{schema}.{name}"),
                    format!("{to_schema}.{}", text(row, 3)),
                ));
            }
            CatalogPart::Protection => {
                let item = text(row, 3);
                self.protections.push(Protection {
                    schema,
                    table: name,
                    kind: match text(row, 2).trim() {
                        "MASK" => ProtectionKind::Mask(item),
                        _ => ProtectionKind::RowSecurity(item),
                    },
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[&str]) -> Row {
        cells.iter().map(|c| Some(c.to_string())).collect()
    }

    #[test]
    fn catalog_rows_become_tables_with_keys_and_clustering() {
        let mut c = Catalog::default();
        c.apply(
            CatalogPart::Columns,
            Ok(vec![
                row(&["dbo", "Sale", "Id", "bigint", "8", "19", "0", "0", "1"]),
                row(&["dbo", "Sale", "At", "datetime2", "8", "26", "6", "1", "0"]),
                row(&[
                    "dbo", "Sale", "Note", "varchar", "-1", "0", "0", "true", "0",
                ]),
            ]),
        );
        c.apply(
            CatalogPart::Keys,
            Ok(vec![row(&["dbo", "Sale", "PK_Sale", "PK", "Id"])]),
        );
        c.apply(
            CatalogPart::Clustering,
            Ok(vec![row(&["dbo", "Sale", "At"])]),
        );
        let t = c.table("DBO", "sale").unwrap();
        assert!(t.columns[0].identity && !t.columns[0].nullable);
        assert_eq!(t.columns[1].ty.render(), "datetime2(6)");
        assert_eq!(t.columns[2].ty.render(), "varchar(max)");
        assert_eq!(t.primary_key.as_ref().unwrap().columns, ["Id"]);
        assert_eq!(t.cluster_by, ["At"]);
        assert!(c.unread.is_empty());
    }

    #[test]
    fn a_key_without_columns_stays_in_the_list() {
        let mut c = Catalog::default();
        c.apply(
            CatalogPart::Columns,
            Ok(vec![row(&[
                "dbo", "a", "x", "int", "4", "10", "0", "0", "0",
            ])]),
        );
        let mut key = row(&["dbo", "a", "PK_a", "PK"]);
        key.extend([None, None]);
        let mut zero = row(&["dbo", "a", "UQ_a", "UQ", "x"]);
        zero.push(Some("0".into()));
        c.apply(CatalogPart::Keys, Ok(vec![key, zero]));
        let mut foreign = row(&["dbo", "a", "FK_a"]);
        foreign.extend([None, None, None, None]);
        c.apply(CatalogPart::ForeignKeys, Ok(vec![foreign]));
        let t = &c.tables[0];
        assert!(!t.primary_key.as_ref().unwrap().is_known());
        assert!(!t.uniques[0].is_known(), "no order, no key");
        assert!(!t.foreign_keys[0].is_known());
        for part in [CatalogPart::Keys, CatalogPart::ForeignKeys] {
            assert!(part.sql().contains("LEFT JOIN sys.columns"));
        }
    }

    #[test]
    fn names_that_differ_in_case_are_two_tables() {
        let mut c = Catalog::default();
        c.apply(
            CatalogPart::Columns,
            Ok(vec![
                row(&["dbo", "Sale", "Id", "int", "4", "10", "0", "0", "0"]),
                row(&["dbo", "sale", "Id", "int", "4", "10", "0", "0", "0"]),
            ]),
        );
        assert_eq!(c.tables.len(), 2);
        assert_eq!(c.table("dbo", "sale").unwrap().name, "sale");
    }

    #[test]
    fn a_cut_definition_is_unread_not_shortened() {
        let mut c = Catalog::default();
        c.apply(
            CatalogPart::Modules,
            Ok(vec![
                row(&["dbo", "a", "V ", "9", "CREATE", " V😀", ""]),
                row(&["dbo", "b", "P ", "99", "CREATE", " P", ""]),
            ]),
        );
        assert_eq!(c.modules[0].definition, None, "9 is not the length");
        c.apply(
            CatalogPart::Modules,
            Ok(vec![row(&["dbo", "a", "V ", "10", "CREATE", " V😀", ""])]),
        );
        assert_eq!(c.modules[2].definition.as_deref(), Some("CREATE V😀"));
        assert_eq!(c.modules[1].definition, None);
    }

    #[test]
    fn a_refused_read_is_kept_as_a_gap() {
        let mut c = Catalog::default();
        c.apply(CatalogPart::Modules, Err("denied".into()));
        assert!(c.is_unread(CatalogPart::Modules));
        assert!(!c.is_unread(CatalogPart::Keys));
    }

    #[test]
    fn unicode_lengths_count_characters() {
        assert_eq!(
            SqlType::from_catalog("nvarchar", 100, 0, 0).render(),
            "nvarchar(50)"
        );
        assert_eq!(
            SqlType::from_catalog("nvarchar", -1, 0, 0).render(),
            "nvarchar(max)"
        );
    }

    #[test]
    fn no_read_uses_for_xml() {
        for part in CatalogPart::ALL {
            let sql = part.sql().to_uppercase();
            assert!(sql.starts_with("SELECT") && !sql.contains("FOR XML"));
        }
    }
}
