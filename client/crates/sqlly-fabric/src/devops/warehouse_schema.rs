//! Tables in a warehouse definition, and what a deployment could lose.
//!
//! A warehouse definition is a SQL project with one `CREATE TABLE` per file
//! (<https://learn.microsoft.com/en-us/rest/api/fabric/articles/item-management/definitions/warehouse-definition>).
//! Anything here that cannot be read is reported as not checked, never as
//! safe.

use std::collections::BTreeMap;

use crate::definition::DecodedDefinition;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// Lowercase, without spaces: `varchar(50)`.
    pub data_type: String,
    pub not_null: bool,
    /// `IDENTITY`, a computed expression or another option that changes how
    /// the column is stored; empty when it has none.
    pub options: String,
    /// Lowercase; empty when the definition names none.
    pub collation: String,
}

impl Column {
    fn type_text(&self) -> String {
        match self.collation.as_str() {
            "" => self.data_type.clone(),
            collation => format!("{} collate {collation}", self.data_type),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    /// `schema.name`.
    pub name: String,
    pub columns: Vec<Column>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WarehouseSchema {
    /// By exact name: a warehouse tells `Sales` from `sales` unless it was
    /// created with another collation.
    pub tables: BTreeMap<String, Table>,
    /// Definition files that create a table SQLLY could not read.
    pub unread: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Quoted(String),
    Text(String),
    Symbol(char),
}

/// Splits T-SQL into tokens, dropping comments. `None` when a quote or
/// comment never ends.
fn tokens(sql: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    // Reads to `close`, where a doubled `close` stands for itself.
    let quoted = |mut at: usize, close: char| -> Option<(String, usize)> {
        let mut text = String::new();
        loop {
            let c = *chars.get(at)?;
            if c != close {
                text.push(c);
                at += 1;
            } else if chars.get(at + 1) == Some(&close) {
                text.push(close);
                at += 2;
            } else {
                return Some((text, at + 1));
            }
        }
    };
    while let Some(&c) = chars.get(i) {
        let next = chars.get(i + 1).copied();
        if c == '-' && next == Some('-') {
            while chars.get(i).is_some_and(|c| *c != '\n') {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 1;
            i += 2;
            while depth > 0 {
                match (*chars.get(i)?, chars.get(i + 1)) {
                    ('*', Some('/')) => {
                        depth -= 1;
                        i += 2;
                    }
                    ('/', Some('*')) => {
                        depth += 1;
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
        } else if c == '[' || c == '"' {
            let (text, end) = quoted(i + 1, if c == '[' { ']' } else { '"' })?;
            out.push(Token::Quoted(text));
            i = end;
        } else if c == '\'' {
            let (text, end) = quoted(i + 1, '\'')?;
            out.push(Token::Text(text));
            i = end;
        } else if c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$') {
            let start = i;
            while chars
                .get(i)
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$'))
            {
                i += 1;
            }
            out.push(Token::Word(chars[start..i].iter().collect()));
        } else {
            if !c.is_whitespace() && c != '\u{feff}' {
                out.push(Token::Symbol(c));
            }
            i += 1;
        }
    }
    Some(out)
}

fn is_word(token: Option<&Token>, word: &str) -> bool {
    matches!(token, Some(Token::Word(w)) if w.eq_ignore_ascii_case(word))
}

fn name_of(token: Option<&Token>) -> Option<&str> {
    match token? {
        Token::Word(name) | Token::Quoted(name) => Some(name),
        _ => None,
    }
}

/// Reads the `CREATE TABLE` at `at`, returning the table and where it ends.
fn parse_table(tokens: &[Token], at: usize) -> Option<Table> {
    let mut i = at + 2;
    let mut path = vec![name_of(tokens.get(i))?.to_string()];
    i += 1;
    while tokens.get(i) == Some(&Token::Symbol('.')) {
        path.push(name_of(tokens.get(i + 1))?.to_string());
        i += 2;
    }
    if tokens.get(i) != Some(&Token::Symbol('(')) {
        // CREATE TABLE … AS SELECT or CLONE OF lists no columns.
        return None;
    }
    i += 1;
    let mut entries: Vec<Vec<Token>> = vec![Vec::new()];
    let mut depth = 1;
    loop {
        let token = tokens.get(i)?.clone();
        i += 1;
        match token {
            Token::Symbol('(') => depth += 1,
            Token::Symbol(')') => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Token::Symbol(',') if depth == 1 => {
                entries.push(Vec::new());
                continue;
            }
            _ => {}
        }
        entries.last_mut()?.push(token);
    }
    let table_level = |entry: &[Token]| {
        ["constraint", "primary", "unique", "foreign", "check"]
            .iter()
            .any(|w| is_word(entry.first(), w))
    };
    let columns = entries
        .iter()
        .filter(|e| !e.is_empty() && !table_level(e))
        .map(|e| parse_column(e))
        .collect::<Option<Vec<_>>>()?;
    if columns.is_empty() {
        return None;
    }
    let name = path.pop()?;
    let schema = path.pop().unwrap_or_else(|| "dbo".to_string());
    Some(Table {
        name: format!("{schema}.{name}"),
        columns,
    })
}

fn render(tokens: &[Token]) -> String {
    tokens
        .iter()
        .map(|t| match t {
            Token::Word(w) => w.to_lowercase(),
            Token::Quoted(q) => q.to_lowercase(),
            Token::Text(t) => format!("'{t}'"),
            Token::Symbol(c) => c.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_column(entry: &[Token]) -> Option<Column> {
    let name = name_of(entry.first())?.to_string();
    if is_word(entry.get(1), "as") {
        return Some(Column {
            name,
            data_type: "computed".into(),
            not_null: false,
            options: render(&entry[2..]),
            collation: String::new(),
        });
    }
    let mut data_type = name_of(entry.get(1))?.to_lowercase();
    let mut i = 2;
    // `[sys].[varchar]` and `dbo.MyType`.
    while entry.get(i) == Some(&Token::Symbol('.')) {
        data_type = name_of(entry.get(i + 1))?.to_lowercase();
        i += 2;
    }
    if entry.get(i) == Some(&Token::Symbol('(')) {
        let end = i + entry[i..].iter().position(|t| t == &Token::Symbol(')'))?;
        data_type.push_str(&render(&entry[i..=end]).replace(' ', ""));
        i = end + 1;
    }
    let rest = &entry[i..];
    let not_null = rest
        .windows(2)
        .any(|w| is_word(w.first(), "not") && is_word(w.get(1), "null"));
    let options = if rest.iter().any(|t| is_word(Some(t), "identity")) {
        "identity".to_string()
    } else {
        String::new()
    };
    let collation = rest
        .iter()
        .position(|t| is_word(Some(t), "collate"))
        .and_then(|at| name_of(rest.get(at + 1)))
        .map(str::to_lowercase)
        .unwrap_or_default();
    Some(Column {
        name,
        data_type,
        not_null,
        options,
        collation,
    })
}

/// Every table the definition creates. `None` when it holds no SQL files at
/// all, such as a definition sent as a compiled package.
pub fn read_schema(def: &DecodedDefinition) -> Option<WarehouseSchema> {
    let is_sql = |path: &str| path.to_ascii_lowercase().ends_with(".sql");
    let has_project = def
        .parts
        .iter()
        .any(|p| p.path.to_ascii_lowercase().ends_with(".sqlproj"));
    if !has_project && !def.parts.iter().any(|p| is_sql(&p.path)) {
        return None;
    }
    let mut out = WarehouseSchema::default();
    out.unread.extend(
        def.rejected
            .iter()
            .filter(|r| is_sql(&r.raw_path))
            .map(|r| r.raw_path.clone()),
    );
    for part in def.parts.iter().filter(|p| is_sql(&p.path)) {
        // Saved queries, not part of the warehouse's objects.
        if part
            .path
            .to_ascii_lowercase()
            .starts_with(".sharedqueries/")
        {
            continue;
        }
        let Some(tokens) = part.text.as_deref().and_then(tokens) else {
            out.unread.push(part.path.clone());
            continue;
        };
        let starts: Vec<usize> = (0..tokens.len())
            .filter(|&i| is_word(tokens.get(i), "create") && is_word(tokens.get(i + 1), "table"))
            // A temporary table inside a procedure is not a warehouse table.
            .filter(|&i| !name_of(tokens.get(i + 2)).is_some_and(|n| n.starts_with('#')))
            .collect();
        for at in starts {
            match parse_table(&tokens, at) {
                Some(table) => {
                    out.tables.insert(table.name.clone(), table);
                }
                None => out.unread.push(part.path.clone()),
            }
        }
    }
    out.unread.dedup();
    Some(out)
}

/// One way a table could lose data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LossReason {
    ColumnRemoved {
        column: String,
    },
    TypeChanged {
        column: String,
        from: String,
        to: String,
    },
    /// Rows without a value have to be filled or refused.
    BecameRequired {
        column: String,
    },
    /// Identity or computed columns cannot be changed in place.
    Rebuilt {
        column: String,
    },
    /// A new required column; existing rows get a default Fabric picks.
    RequiredColumnAdded {
        column: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRisk {
    pub table: String,
    pub reasons: Vec<LossReason>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SchemaCheck {
    pub risks: Vec<TableRisk>,
    /// Tables that exist only in the target. Fabric keeps them.
    pub only_in_target: Vec<String>,
    pub new_tables: Vec<String>,
    /// Tables on both sides that were compared.
    pub compared: usize,
    /// Definition files with a table that could not be read, on either side.
    pub unread: Vec<String>,
}

fn split_type(data_type: &str) -> (&str, Vec<&str>) {
    match data_type.split_once('(') {
        Some((base, args)) => (base, args.trim_end_matches(')').split(',').collect()),
        None => (data_type, Vec::new()),
    }
}

/// Whether every value of `from` fits `to` unchanged. Only changes known to
/// be safe return true.
fn widens(from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    let ((from_base, from_args), (to_base, to_args)) = (split_type(from), split_type(to));
    let canonical = |base: &str| match base {
        "integer" => "int".to_string(),
        "dec" | "numeric" => "decimal".to_string(),
        other => other.to_string(),
    };
    let (from_base, to_base) = (canonical(from_base), canonical(to_base));
    const INTEGERS: [&str; 4] = ["tinyint", "smallint", "int", "bigint"];
    let rank = |b: &str| INTEGERS.iter().position(|i| *i == b);
    if let (Some(a), Some(b)) = (rank(&from_base), rank(&to_base)) {
        return a <= b;
    }
    let length = |args: &[&str]| match args {
        [] => Some(1),
        [arg] if *arg == "max" => Some(u32::MAX),
        [arg] => arg.parse::<u32>().ok(),
        _ => None,
    };
    match (from_base.as_str(), to_base.as_str()) {
        ("varchar", "varchar")
        | ("varbinary", "varbinary")
        | ("nvarchar", "nvarchar")
        | ("char", "varchar") => {
            matches!((length(&from_args), length(&to_args)), (Some(a), Some(b)) if a <= b)
        }
        ("decimal", "decimal") => {
            let parts = |args: &[&str]| -> Option<(u32, u32)> {
                Some(match args {
                    [] => (18, 0),
                    [p] => (p.parse().ok()?, 0),
                    [p, s] => (p.parse().ok()?, s.parse().ok()?),
                    _ => return None,
                })
            };
            matches!(
                (parts(&from_args), parts(&to_args)),
                (Some((p1, s1)), Some((p2, s2)))
                    if s1 <= s2 && p1.saturating_sub(s1) <= p2.saturating_sub(s2)
            )
        }
        ("datetime2", "datetime2") | ("time", "time") => {
            let digits = |args: &[&str]| match args {
                [] => Some(7),
                [arg] => arg.parse::<u32>().ok(),
                _ => None,
            };
            matches!((digits(&from_args), digits(&to_args)), (Some(a), Some(b)) if a <= b)
        }
        ("real", "float") => to_args.is_empty(),
        _ => false,
    }
}

/// The table that `key` means on the other side. The definitions do not say
/// whether the warehouse tells names apart by case, so a table that differs
/// only in case is compared too: in most warehouses it is the same one.
fn counterpart<'a>(
    key: &str,
    own: &WarehouseSchema,
    other: &'a WarehouseSchema,
) -> Option<&'a Table> {
    other.tables.get(key).or_else(|| {
        other
            .tables
            .iter()
            .find(|(k, _)| k.to_lowercase() == key.to_lowercase() && !own.tables.contains_key(*k))
            .map(|(_, t)| t)
    })
}

/// What deploying `source` over `target` could do to the target's tables.
pub fn compare(source: &WarehouseSchema, target: &WarehouseSchema) -> SchemaCheck {
    let mut out = SchemaCheck {
        unread: source
            .unread
            .iter()
            .chain(&target.unread)
            .cloned()
            .collect(),
        ..Default::default()
    };
    for (key, new) in &source.tables {
        let Some(old) = counterpart(key, source, target) else {
            out.new_tables.push(new.name.clone());
            continue;
        };
        out.compared += 1;
        let find = |t: &Table, name: &str| {
            let same_case = t.columns.iter().find(|c| c.name == name);
            same_case
                .or_else(|| {
                    let name = name.to_lowercase();
                    t.columns.iter().find(|c| c.name.to_lowercase() == name)
                })
                .cloned()
        };
        let mut reasons = Vec::new();
        for was in &old.columns {
            let column = was.name.clone();
            let Some(now) = find(new, &column) else {
                reasons.push(LossReason::ColumnRemoved { column });
                continue;
            };
            if was.options != now.options {
                reasons.push(LossReason::Rebuilt {
                    column: column.clone(),
                });
            }
            if !widens(&was.data_type, &now.data_type) || was.collation != now.collation {
                reasons.push(LossReason::TypeChanged {
                    column: column.clone(),
                    from: was.type_text(),
                    to: now.type_text(),
                });
            }
            if now.not_null && !was.not_null {
                reasons.push(LossReason::BecameRequired { column });
            }
        }
        for now in &new.columns {
            if now.not_null && now.options.is_empty() && find(old, &now.name).is_none() {
                reasons.push(LossReason::RequiredColumnAdded {
                    column: now.name.clone(),
                });
            }
        }
        if !reasons.is_empty() {
            out.risks.push(TableRisk {
                table: old.name.clone(),
                reasons,
            });
        }
    }
    out.only_in_target = target
        .tables
        .iter()
        .filter(|(key, _)| counterpart(key, target, source).is_none())
        .map(|(_, t)| t.name.clone())
        .collect();
    out.unread.sort();
    out.unread.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedPart, PartKind};

    fn definition(files: &[(&str, &str)]) -> DecodedDefinition {
        DecodedDefinition {
            parts: files
                .iter()
                .map(|(path, text)| DecodedPart {
                    path: path.to_string(),
                    kind: PartKind::Text,
                    bytes: text.as_bytes().to_vec(),
                    sha256: String::new(),
                    text: Some(text.to_string()),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn schema(sql: &str) -> WarehouseSchema {
        read_schema(&definition(&[("dbo/Tables/t.sql", sql)])).unwrap()
    }

    #[test]
    fn reads_the_shapes_a_sql_project_writes() {
        let s = schema(
            "-- CREATE TABLE nope (x int)\r\nCREATE TABLE [dbo].[Fact, Sales] (\r\n  [Id] BIGINT IDENTITY NOT NULL,\r\n  [Amount] DECIMAL (18, 2) NULL,\r\n  [Note] VARCHAR (MAX) NULL /* a ) comment */,\r\n  CONSTRAINT [PK] PRIMARY KEY NONCLUSTERED ([Id]) NOT ENFORCED\r\n);\r\nGO\r\n",
        );
        assert!(s.unread.is_empty());
        let t = &s.tables["dbo.Fact, Sales"];
        let types: Vec<_> = t.columns.iter().map(|c| c.data_type.as_str()).collect();
        assert_eq!(types, ["bigint", "decimal(18,2)", "varchar(max)"]);
        assert!(t.columns[0].not_null && !t.columns[1].not_null);
        assert_eq!(t.columns[0].options, "identity");
    }

    #[test]
    fn a_table_that_cannot_be_read_is_reported() {
        for sql in [
            "CREATE TABLE dbo.T AS SELECT 1 AS a",
            "CREATE TABLE dbo.T (a int",
            "CREATE TABLE dbo.T (a varchar(10) DEFAULT 'x)",
        ] {
            assert_eq!(schema(sql).unread, ["dbo/Tables/t.sql"], "{sql}");
        }
        assert_eq!(read_schema(&definition(&[("sqldw.dacpac", "")])), None);
        assert!(schema("CREATE TABLE #tmp (a int)").unread.is_empty());
    }

    #[test]
    fn lists_every_way_a_table_could_lose_data() {
        let target = schema(
            "CREATE TABLE dbo.T (Gone int, Short varchar(50), Req int NULL, Id int, Same int)",
        );
        let source = schema(
            "CREATE TABLE dbo.T (Short varchar(20), Req int NOT NULL, Id int IDENTITY, Same bigint, Extra int NOT NULL)",
        );
        let check = compare(&source, &target);
        assert_eq!(check.compared, 1);
        assert_eq!(check.risks.len(), 1);
        assert_eq!(check.risks[0].table, "dbo.T");
        let col = |c: &str| c.to_string();
        assert_eq!(
            check.risks[0].reasons,
            [
                LossReason::ColumnRemoved {
                    column: col("Gone")
                },
                LossReason::TypeChanged {
                    column: col("Short"),
                    from: "varchar(50)".into(),
                    to: "varchar(20)".into()
                },
                LossReason::BecameRequired { column: col("Req") },
                LossReason::Rebuilt { column: col("Id") },
                LossReason::RequiredColumnAdded {
                    column: col("Extra")
                },
            ]
        );
    }

    #[test]
    fn only_known_safe_type_changes_pass() {
        for (from, to) in [
            ("int", "bigint"),
            ("varchar(10)", "varchar(max)"),
            ("decimal(10,2)", "decimal(12,4)"),
            ("datetime2(3)", "datetime2(6)"),
            ("numeric(10,2)", "decimal(10,2)"),
        ] {
            assert!(widens(from, to), "{from} to {to}");
        }
        for (from, to) in [
            ("bigint", "int"),
            ("varchar(max)", "varchar(8000)"),
            ("decimal(10,2)", "decimal(10,4)"),
            ("int", "varchar(20)"),
            ("float", "real"),
            ("datetime2(6)", "date"),
        ] {
            assert!(!widens(from, to), "{from} to {to}");
        }
    }

    #[test]
    fn a_table_named_in_another_case_is_compared() {
        let check = compare(
            &schema("CREATE TABLE dbo.orders (id int)"),
            &schema("CREATE TABLE dbo.Orders (Id int, Note varchar(10))"),
        );
        assert!(check.new_tables.is_empty() && check.only_in_target.is_empty());
        assert_eq!(
            check.risks[0].reasons,
            [LossReason::ColumnRemoved {
                column: "Note".into()
            }]
        );
        // Both names on one side: two tables, each with its own counterpart.
        let both = schema("CREATE TABLE dbo.a (x int)\nGO\nCREATE TABLE dbo.A (y int)");
        let check = compare(&both, &both);
        assert_eq!((check.compared, check.risks.len()), (2, 0));
    }

    #[test]
    fn a_changed_collation_is_a_risk() {
        let with = |collation: &str| {
            schema(&format!(
                "CREATE TABLE dbo.T (a varchar(9) {collation} NULL)"
            ))
        };
        let utf8 = with("COLLATE Latin1_General_100_BIN2_UTF8");
        assert!(compare(&utf8, &utf8).risks.is_empty());
        assert_eq!(compare(&with(""), &utf8).risks.len(), 1);
    }

    #[test]
    fn new_and_leftover_tables_are_not_risks() {
        let check = compare(
            &schema("CREATE TABLE dbo.New (a int)"),
            &schema("CREATE TABLE dbo.Old (a int)"),
        );
        assert!(check.risks.is_empty());
        assert_eq!(check.new_tables, ["dbo.New"]);
        assert_eq!(check.only_in_target, ["dbo.Old"]);
    }
}
