//! Reads a T-SQL script (SQL Server, Azure SQL, Synapse or a warehouse) into
//! a [`Catalog`]. It understands the statements that define objects; anything
//! else is left alone, and a table it cannot read is listed, never guessed.

use super::catalog::{
    Catalog, Column, ForeignKey, Key, Module, ModuleKind, OtherObject, SqlType, Table,
};
use super::token::{Kind, Token, batches, name_at, skip_group, tokens};

/// What a script held.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub catalog: Catalog,
    /// Statements that define something but could not be read.
    pub skipped: Vec<String>,
}

impl Parsed {
    // The definition that comes last counts, and a drop before it only made
    // room for it.
    fn put_table(&mut self, table: Table) {
        self.made_again("TABLE", &table.full_name());
        self.catalog
            .tables
            .retain(|t| t.schema != table.schema || t.name != table.name);
        self.catalog.tables.push(table);
    }

    fn put_module(&mut self, module: Module) {
        self.made_again(module.kind.keyword(), &module.full_name());
        self.catalog.modules.retain(|m| {
            m.kind != module.kind || m.schema != module.schema || m.name != module.name
        });
        self.catalog.modules.push(module);
    }

    fn made_again(&mut self, kind: &str, name: &str) {
        let dropped = format!("DROP {kind} {name}");
        self.skipped.retain(|s| *s != dropped);
    }
}

fn schema_and_name(parts: &[String]) -> (String, String) {
    let name = parts.last().cloned().unwrap_or_default();
    let schema = parts
        .len()
        .checked_sub(2)
        .and_then(|ix| parts.get(ix))
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "dbo".to_string());
    (schema, name)
}

/// The text of a script file. SSMS saves generated scripts as UTF-16, so the
/// byte order mark decides; anything else must be UTF-8.
pub fn decode_script(bytes: &[u8]) -> Result<String, String> {
    let wide = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units = rest.as_chunks::<2>().0.iter().map(|b| unit(*b));
        char::decode_utf16(units)
            .collect::<Result<String, _>>()
            .map_err(|_| "the file is not valid UTF-16".to_string())
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => wide(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => wide(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => {
            String::from_utf8(rest.to_vec()).map_err(|_| "the file is not valid UTF-8".to_string())
        }
        _ => String::from_utf8(bytes.to_vec())
            .map_err(|_| "the file is neither UTF-8 nor UTF-16 text".to_string()),
    }
}

pub fn parse_script(sql: &str) -> Parsed {
    let mut out = Parsed::default();
    for batch in batches(sql) {
        parse_batch(batch, &mut out);
    }
    let any = |starts: &[&str]| {
        let mut skipped = out.skipped.iter();
        skipped.any(|s| starts.iter().any(|start| s.starts_with(start)))
    };
    let tables = any(&[
        "CREATE TABLE",
        "ALTER TABLE",
        "DROP TABLE",
        "ALTER SCHEMA",
        "EXEC",
    ]);
    let modules = any(&[
        "DROP VIEW",
        "DROP FUNCTION",
        "DROP PROCEDURE",
        "DROP TRIGGER",
        "ALTER SCHEMA",
        "EXEC",
    ]);
    out.catalog.skipped_tables = tables;
    out.catalog.skipped_modules = modules;
    out
}

fn module_kind(word: &Token) -> Option<ModuleKind> {
    if word.is("view") {
        Some(ModuleKind::View)
    } else if word.is_any(&["proc", "procedure"]) {
        Some(ModuleKind::Procedure)
    } else if word.is("function") {
        Some(ModuleKind::Function)
    } else if word.is("trigger") {
        Some(ModuleKind::Trigger)
    } else {
        None
    }
}

fn parse_batch(batch: &str, out: &mut Parsed) {
    let t = tokens(batch);
    let mut i = 0;
    while i < t.len() {
        if t[i].is("alter") && t.get(i + 1).is_some_and(|t| t.is("table")) {
            i = parse_alter_table(batch, &t, i + 2, out);
            continue;
        }
        // Who may see the data is part of the schema, but not read here.
        if t[i].is_any(&["grant", "deny"]) && is_permission(&t, i + 1) {
            skip(out, t[i].text.to_uppercase());
            while i < t.len() && !t[i].is("to") && !t[i].is_sign(';') {
                i += 1;
            }
            continue;
        }
        if t[i].is("drop") {
            i = parse_drop(&t, i + 1, out);
            continue;
        }
        if t[i].is_any(&["exec", "execute"]) {
            i = parse_exec(&t, i + 1, out);
            continue;
        }
        // Moves an object to another schema.
        if t[i].is("alter") && t.get(i + 1).is_some_and(|t| t.is("schema")) {
            let name = t.get(i + 2).map(|t| t.text.as_str()).unwrap_or_default();
            skip(out, format!("ALTER SCHEMA {name}"));
            i += 2;
            continue;
        }
        // ALTER gives a module's whole text, like CREATE.
        let alter =
            t[i].is("alter") && t.get(i + 1).is_some_and(|word| module_kind(word).is_some());
        if !t[i].is("create") && !alter {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        if t.get(i).is_some_and(|t| t.is("or")) {
            i += 2;
        }
        let Some(word) = t.get(i) else { break };
        if let Some(kind) = module_kind(word) {
            // A module owns the rest of its batch.
            if let Some((parts, _)) = name_at(&t, i + 1) {
                let (schema, name) = schema_and_name(&parts);
                let text = if alter {
                    format!("CREATE{}", batch[t[start].end..].trim_end())
                } else {
                    batch[t[start].start..].trim().to_string()
                };
                out.put_module(Module {
                    kind,
                    schema,
                    name,
                    definition: Some(text),
                });
            }
            return;
        }
        if word.is("table") {
            i = parse_create_table(batch, &t, i + 1, out);
            continue;
        }
        i = parse_other(&t, i, out);
    }
}

/// `DROP TABLE` and `DROP` of a module, after the word `DROP`. A script often
/// drops an object to create it again, so only the drop of one that was read
/// is listed, until its next `CREATE`.
fn parse_drop(t: &[Token], mut i: usize, out: &mut Parsed) -> usize {
    let Some(word) = t.get(i) else { return i };
    let kind = module_kind(word);
    if kind.is_none() && !word.is("table") {
        return i;
    }
    i += 1;
    if t.get(i).is_some_and(|t| t.is("if")) {
        i += 2; // IF EXISTS
    }
    while let Some((parts, next)) = name_at(t, i) {
        let (schema, name) = schema_and_name(&parts);
        let read = match kind {
            Some(kind) => out.catalog.modules.iter().any(|m| {
                m.kind == kind
                    && m.schema.eq_ignore_ascii_case(&schema)
                    && m.name.eq_ignore_ascii_case(&name)
            }),
            None => out.catalog.table(&schema, &name).is_some(),
        };
        if read {
            let kind = kind.map_or("TABLE", ModuleKind::keyword);
            skip(out, format!("DROP {kind} {schema}.{name}"));
        }
        i = next;
        if !t.get(i).is_some_and(|t| t.is_sign(',')) {
            break;
        }
        i += 1;
    }
    i
}

/// What follows `EXEC`. SSMS wraps `CREATE VIEW` and `CREATE PROCEDURE` in
/// `sp_executesql N'…'` when it checks for existing objects, so a literal is
/// read like a batch of its own. SQL put together at run time is listed.
fn parse_exec(t: &[Token], mut i: usize, out: &mut Parsed) -> usize {
    let named = |i: usize| {
        t.get(i).is_some_and(|t| t.text.starts_with('@'))
            && t.get(i + 1).is_some_and(|t| t.is_sign('='))
    };
    if named(i) {
        i += 2; // EXEC @result = …
    }
    if t.get(i).is_some_and(|t| t.is_sign('(')) {
        let end = skip_group(t, i);
        match &t[i + 1..end.saturating_sub(1).max(i + 1)] {
            [text] if text.kind == Kind::Str => parse_batch(&text.text, out),
            _ => skip(out, "EXEC (…)".to_string()),
        }
        return end;
    }
    let Some((parts, mut i)) = name_at(t, i) else {
        return i;
    };
    let procedure = parts.last().map(String::as_str).unwrap_or_default();
    let runs = procedure.eq_ignore_ascii_case("sp_executesql");
    if !runs && !procedure.eq_ignore_ascii_case("sp_rename") {
        return i;
    }
    let first = !named(i) || t[i].is_any(&["@stmt", "@statement", "@objname"]);
    if named(i) {
        i += 2;
    }
    let text = t
        .get(i)
        .filter(|t| first && t.kind == Kind::Str)
        .filter(|_| !t.get(i + 1).is_some_and(|t| t.is_sign('+')));
    match text {
        Some(text) if runs => parse_batch(&text.text, out),
        Some(text) => skip(out, format!("EXEC sp_rename {}", text.text)),
        None => skip(out, format!("EXEC {}", procedure.to_lowercase())),
    }
    i + 1
}

/// `CREATE <something else>`: remembers the kind and the name.
fn parse_other(t: &[Token], mut i: usize, out: &mut Parsed) -> usize {
    const KINDS: &[(&[&str], &str)] = &[
        (&["external", "table"], "EXTERNAL TABLE"),
        (&["external", "data", "source"], "EXTERNAL DATA SOURCE"),
        (&["external", "file", "format"], "EXTERNAL FILE FORMAT"),
        (&["materialized", "view"], "MATERIALIZED VIEW"),
        (&["partition", "function"], "PARTITION FUNCTION"),
        (&["partition", "scheme"], "PARTITION SCHEME"),
        (&["sequence"], "SEQUENCE"),
        (&["synonym"], "SYNONYM"),
        (&["type"], "TYPE"),
        (&["statistics"], "STATISTICS"),
        (&["user"], "USER"),
        (&["role"], "ROLE"),
    ];
    for (words, kind) in KINDS {
        let hit = words
            .iter()
            .enumerate()
            .all(|(n, w)| t.get(i + n).is_some_and(|t| t.is(w)));
        if hit {
            return match name_at(t, i + words.len()) {
                Some((parts, next)) => {
                    out.catalog.others.push(OtherObject {
                        kind: kind.to_string(),
                        name: parts.join("."),
                    });
                    next
                }
                None => i + words.len(),
            };
        }
    }
    // CREATE [UNIQUE] [CLUSTERED|NONCLUSTERED] [COLUMNSTORE] INDEX name ON t
    let from = i;
    while t.get(i).is_some_and(|t| {
        t.is_any(&[
            "unique",
            "clustered",
            "nonclustered",
            "columnstore",
            "primary",
            "xml",
            "spatial",
            "fulltext",
        ])
    }) {
        i += 1;
    }
    if t.get(i).is_some_and(|t| t.is("index"))
        && let Some((parts, next)) = name_at(t, i + 1)
    {
        let on = t
            .get(next)
            .filter(|t| t.is("on"))
            .and_then(|_| name_at(t, next + 1));
        let name = match &on {
            Some((table, _)) => {
                let (schema, table) = schema_and_name(table);
                format!("{schema}.{table}.{}", parts.join("."))
            }
            None => parts.join("."),
        };
        out.catalog.others.push(OtherObject {
            kind: "INDEX".to_string(),
            name,
        });
        return on.map_or(next, |(_, n)| n);
    }
    if let Some(word) = t.get(from).filter(|t| t.kind == Kind::Word)
        && !word.is_any(&["schema", "database", "login"])
    {
        let rest = t.get(from + 1).filter(|t| t.is_name());
        let rest = rest.map(|t| format!(" {}", t.text)).unwrap_or_default();
        skip(out, format!("CREATE {}{rest}", word.text.to_uppercase()));
    }
    from + 1
}

/// Column names in the group that opens at `i`, without `ASC`/`DESC`.
fn name_list(t: &[Token], i: usize) -> (Vec<String>, usize) {
    if !t.get(i).is_some_and(|t| t.is_sign('(')) {
        return (Vec::new(), i);
    }
    let end = skip_group(t, i);
    let mut names = Vec::new();
    let mut fresh = true;
    for token in &t[i + 1..end.saturating_sub(1).max(i + 1)] {
        if token.is_sign(',') {
            fresh = true;
        } else if fresh && token.is_name() {
            names.push(token.text.clone());
            fresh = false;
        }
    }
    (names, end)
}

/// `[CLUSTERED|NONCLUSTERED] (cols)` after `PRIMARY KEY` or `UNIQUE`.
fn key_columns(t: &[Token], mut i: usize) -> (Vec<String>, usize) {
    while t
        .get(i)
        .is_some_and(|t| t.is_any(&["clustered", "nonclustered", "hash"]))
    {
        i += 1;
    }
    name_list(t, i)
}

/// A table-level constraint at `i`, after `CONSTRAINT name`. `None` when it
/// is not one.
fn table_constraint(
    batch: &str,
    t: &[Token],
    i: usize,
    name: &str,
    table: &mut Table,
) -> Option<usize> {
    let first = t.get(i)?;
    if first.is("primary") {
        let (columns, next) = key_columns(t, i + 2);
        table.primary_key = Some(Key {
            name: or_name(name, "PK", &table.name),
            columns,
        });
        return Some(next);
    }
    if first.is("unique") {
        let (columns, next) = key_columns(t, i + 1);
        table.uniques.push(Key {
            name: or_name(name, "UQ", &format!("{}_{}", table.name, columns.join("_"))),
            columns,
        });
        return Some(next);
    }
    if first.is("foreign") {
        let (columns, next) = name_list(t, i + 2);
        if !t.get(next).is_some_and(|t| t.is("references")) {
            return Some(next);
        }
        let (parts, next) = name_at(t, next + 1)?;
        let (ref_schema, ref_table) = schema_and_name(&parts);
        let (ref_columns, next) = name_list(t, next);
        table.foreign_keys.push(ForeignKey {
            name: or_name(name, "FK", &format!("{}_{}", table.name, columns.join("_"))),
            columns,
            ref_schema,
            ref_table,
            ref_columns,
        });
        return Some(next);
    }
    if first.is("check") {
        let open = i + 1;
        let end = skip_group(t, open);
        table.checks.push(slice(batch, t, open, end));
        return Some(end);
    }
    None
}

fn or_name(given: &str, prefix: &str, table: &str) -> String {
    if given.is_empty() {
        format!("{prefix}_{table}")
    } else {
        given.to_string()
    }
}

/// The source text of tokens `from..to`.
fn slice(batch: &str, t: &[Token], from: usize, to: usize) -> String {
    match (t.get(from), t.get(to.saturating_sub(1))) {
        (Some(a), Some(b)) if b.end >= a.start => batch[a.start..b.end].to_string(),
        _ => String::new(),
    }
}

/// Splits the group that opens at `open` at its top-level commas.
fn elements(t: &[Token], open: usize) -> (Vec<(usize, usize)>, usize) {
    let end = skip_group(t, open);
    let last = end.saturating_sub(1);
    let mut out = Vec::new();
    let mut from = open + 1;
    let mut i = from;
    while i < last {
        if t[i].is_sign('(') {
            i = skip_group(t, i);
            continue;
        }
        if t[i].is_sign(',') {
            out.push((from, i));
            from = i + 1;
        }
        i += 1;
    }
    if from < last {
        out.push((from, last));
    }
    (out, end)
}

fn parse_create_table(batch: &str, t: &[Token], i: usize, out: &mut Parsed) -> usize {
    let Some((parts, next)) = name_at(t, i) else {
        return i;
    };
    let (schema, name) = schema_and_name(&parts);
    if name.starts_with('#') {
        return next;
    }
    if !t.get(next).is_some_and(|t| t.is_sign('(')) {
        // CREATE TABLE … AS SELECT, AS CLONE OF, or a graph/file table.
        out.skipped.push(format!("CREATE TABLE {schema}.{name}"));
        return next;
    }
    let mut table = Table {
        schema,
        name,
        ..Table::default()
    };
    let (parts, mut i) = elements(t, next);
    for (from, to) in parts {
        parse_element(batch, &t[..to], from, &mut table);
    }
    // PRIMARY KEY makes its columns NOT NULL when it is part of the table.
    if let Some(key) = &table.primary_key {
        for c in &mut table.columns {
            if key.columns.iter().any(|k| k.eq_ignore_ascii_case(&c.name)) {
                c.nullable = false;
            }
        }
    }
    // Options after the column list, up to the next statement.
    while i < t.len() {
        if t[i].is_sign(';')
            || t[i].is_any(&[
                "create", "alter", "drop", "insert", "exec", "execute", "set", "if",
            ])
        {
            break;
        }
        if t[i].is_any(&["as", "select"]) {
            out.skipped
                .push(format!("CREATE TABLE {}", table.full_name()));
            return i;
        }
        if t[i].is("cluster") && t.get(i + 1).is_some_and(|t| t.is("by")) {
            let (columns, next) = name_list(t, i + 2);
            table.cluster_by = columns;
            i = next;
            continue;
        }
        for option in [
            "distribution",
            "partition",
            "memory_optimized",
            "system_versioning",
            "ledger",
            "heap",
        ] {
            if t[i].is(option) {
                table.options.push(option.to_uppercase());
            }
        }
        if t[i].is("on") && t.get(i + 2).is_some_and(|t| t.is_sign('(')) {
            table.options.push("PARTITION".to_string());
        }
        i += 1;
    }
    out.put_table(table);
    i
}

fn parse_element(batch: &str, t: &[Token], mut i: usize, table: &mut Table) {
    let mut name = String::new();
    if t.get(i).is_some_and(|t| t.is("constraint"))
        && let Some(n) = t.get(i + 1)
    {
        name = n.text.clone();
        i += 2;
    }
    if table_constraint(batch, t, i, &name, table).is_some() {
        return;
    }
    let Some(first) = t.get(i) else { return };
    if first.is("index") {
        table.options.push("INDEX".to_string());
        return;
    }
    if first.is("period") {
        table.options.push("SYSTEM_VERSIONING".to_string());
        return;
    }
    if !first.is_name() {
        return;
    }
    let column_name = first.text.clone();
    let mut column = Column {
        name: column_name.clone(),
        nullable: true,
        ..Column::default()
    };
    i += 1;
    if t.get(i).is_some_and(|t| t.is("as")) {
        column.computed = Some(slice(batch, t, i + 1, t.len()));
        table.columns.push(column);
        return;
    }
    let Some((parts, next)) = name_at(t, i) else {
        return;
    };
    column.ty = SqlType::plain(&match parts.as_slice() {
        [schema, name] if schema.eq_ignore_ascii_case("sys") => name.clone(),
        parts => parts.join("."),
    });
    i = next;
    if t.get(i).is_some_and(|t| t.is_sign('(')) {
        let end = skip_group(t, i);
        type_arguments(&mut column.ty, &t[i + 1..end.saturating_sub(1).max(i + 1)]);
        i = end;
    }
    i = column_options(batch, t, i, &mut column, table);
    debug_assert!(i >= t.len());
    table.columns.push(column);
}

fn type_arguments(ty: &mut SqlType, args: &[Token]) {
    if args.iter().any(|a| a.is("max")) {
        ty.length = Some(-1);
        return;
    }
    let numbers: Vec<i32> = args.iter().filter_map(|a| a.text.parse().ok()).collect();
    let small = |n: Option<&i32>| n.and_then(|n| u8::try_from(*n).ok());
    match ty.name.as_str() {
        "decimal" | "numeric" | "dec" | "float" => {
            ty.precision = small(numbers.first());
            ty.scale = small(numbers.get(1));
        }
        "datetime2" | "datetimeoffset" | "time" => ty.scale = small(numbers.first()),
        _ => ty.length = numbers.first().copied(),
    }
}

/// Reads the options after a column's type to the end of `t`.
fn column_options(
    batch: &str,
    t: &[Token],
    mut i: usize,
    column: &mut Column,
    table: &mut Table,
) -> usize {
    let mut name = String::new();
    while i < t.len() {
        let token = &t[i];
        if token.is("constraint") {
            name = t.get(i + 1).map(|t| t.text.clone()).unwrap_or_default();
            i += 2;
        } else if token.is("not") && t.get(i + 1).is_some_and(|t| t.is("null")) {
            column.nullable = false;
            i += 2;
        } else if token.is("null") {
            column.nullable = true;
            i += 1;
        } else if token.is("identity") {
            column.identity = true;
            column.nullable = false;
            i += 1;
            if t.get(i).is_some_and(|t| t.is_sign('(')) {
                let end = skip_group(t, i);
                column.identity_seed = Some(seed(&t[i + 1..end.saturating_sub(1).max(i + 1)]));
                i = end;
            }
        } else if token.is("collate") {
            column.collation = t.get(i + 1).map(|t| t.text.clone());
            i += 2;
        } else if token.is("default") {
            let from = i + 1;
            i = expression_end(t, from);
            column.default = Some(slice(batch, t, from, i));
        } else if token.is("primary") {
            column.nullable = false;
            i += 2;
            while t
                .get(i)
                .is_some_and(|t| t.is_any(&["clustered", "nonclustered"]))
            {
                i += 1;
            }
            table.primary_key = Some(Key {
                name: or_name(&std::mem::take(&mut name), "PK", &table.name),
                columns: vec![column.name.clone()],
            });
        } else if token.is("unique") {
            i += 1;
            table.uniques.push(Key {
                name: or_name(
                    &std::mem::take(&mut name),
                    "UQ",
                    &format!("{}_{}", table.name, column.name),
                ),
                columns: vec![column.name.clone()],
            });
        } else if token.is("references") {
            let Some((parts, next)) = name_at(t, i + 1) else {
                i += 1;
                continue;
            };
            let (ref_schema, ref_table) = schema_and_name(&parts);
            let (ref_columns, next) = name_list(t, next);
            table.foreign_keys.push(ForeignKey {
                name: or_name(
                    &std::mem::take(&mut name),
                    "FK",
                    &format!("{}_{}", table.name, column.name),
                ),
                columns: vec![column.name.clone()],
                ref_schema,
                ref_table,
                ref_columns,
            });
            i = next;
        } else if token.is("check") {
            let end = skip_group(t, i + 1);
            table.checks.push(slice(batch, t, i + 1, end));
            i = end;
        } else if token.is_any(&["sparse", "rowguidcol", "masked", "encrypted", "generated"]) {
            column.options.push(token.text.to_uppercase());
            i += 1;
        } else if token.is_sign('(') {
            i = skip_group(t, i);
        } else {
            i += 1;
        }
    }
    i
}

fn seed(args: &[Token]) -> (i64, i64) {
    let mut numbers = Vec::new();
    let mut negative = false;
    for a in args {
        if a.is_sign('-') {
            negative = true;
        } else if let Ok(n) = a.text.parse::<i64>() {
            numbers.push(if negative { -n } else { n });
            negative = false;
        }
    }
    (
        numbers.first().copied().unwrap_or(1),
        numbers.get(1).copied().unwrap_or(1),
    )
}

/// The end of a `DEFAULT` expression: a group, a signed number, a literal,
/// or a name with an optional argument list.
fn expression_end(t: &[Token], mut i: usize) -> usize {
    while t.get(i).is_some_and(|t| t.is_sign('-') || t.is_sign('+')) {
        i += 1;
    }
    if t.get(i).is_some_and(|t| t.is_sign('(')) {
        return skip_group(t, i);
    }
    let next = name_at(t, i).map_or(i + 1, |(_, n)| n);
    if t.get(next).is_some_and(|t| t.is_sign('(')) {
        skip_group(t, next)
    } else {
        next.min(t.len())
    }
}

fn skip(out: &mut Parsed, what: String) {
    if !out.skipped.contains(&what) {
        out.skipped.push(what);
    }
}

/// Whether the word at `i` starts a permission, as in `GRANT SELECT ON …`.
fn is_permission(t: &[Token], i: usize) -> bool {
    t.get(i).is_some_and(|t| {
        t.is_any(&[
            "select",
            "insert",
            "update",
            "delete",
            "execute",
            "exec",
            "control",
            "view",
            "alter",
            "create",
            "references",
            "take",
            "unmask",
            "all",
            "administer",
        ])
    })
}

/// `ALTER TABLE`: the constraints and defaults it adds. Anything else that
/// changes the table is listed as not read, since the table would otherwise
/// look like it still has its old shape.
fn parse_alter_table(batch: &str, t: &[Token], i: usize, out: &mut Parsed) -> usize {
    let Some((parts, mut i)) = name_at(t, i) else {
        return i;
    };
    let (schema, name) = schema_and_name(&parts);
    let label = format!("ALTER TABLE {schema}.{name}");
    if t.get(i).is_some_and(|t| t.is("with")) {
        i += 2; // WITH CHECK | NOCHECK
    }
    // These leave columns and keys as they are.
    if t.get(i)
        .is_some_and(|t| t.is_any(&["check", "nocheck", "enable", "disable", "rebuild", "set"]))
    {
        return i + 1;
    }
    if !t.get(i).is_some_and(|t| t.is("add")) {
        skip(out, label);
        return i;
    }
    i += 1;
    let Some(table) = out.catalog.table_mut(&schema, &name) else {
        skip(out, label);
        return i;
    };
    // One ADD can hold several constraints, with commas between them.
    loop {
        let mut constraint = String::new();
        if t.get(i).is_some_and(|t| t.is("constraint")) {
            constraint = t.get(i + 1).map(|t| t.text.clone()).unwrap_or_default();
            i += 2;
        }
        if t.get(i).is_some_and(|t| t.is("default")) {
            let from = i + 1;
            i = expression_end(t, from);
            if t.get(i).is_some_and(|t| t.is("for"))
                && let Some(column) = t.get(i + 1)
            {
                let value = slice(batch, t, from, i);
                if let Some(c) = table
                    .columns
                    .iter_mut()
                    .find(|c| c.name.eq_ignore_ascii_case(&column.text))
                {
                    c.default = Some(value);
                }
                i += 2;
            }
        } else if let Some(next) = table_constraint(batch, t, i, &constraint, table) {
            i = next;
        } else {
            skip(out, label);
            return i;
        }
        match next_added(t, i) {
            Some(next) => i = next,
            None => return i,
        }
    }
}

/// The index after the comma that follows a constraint and its options, when
/// there is one.
fn next_added(t: &[Token], mut i: usize) -> Option<usize> {
    loop {
        let token = t.get(i)?;
        if token.is_sign(',') {
            return Some(i + 1);
        }
        if token.is_sign('(') {
            i = skip_group(t, i);
        } else if token.is_any(&[
            "not",
            "enforced",
            "with",
            "on",
            "delete",
            "update",
            "cascade",
            "no",
            "action",
            "set",
            "null",
            "default",
            "for",
            "replication",
        ]) || t.get(i.checked_sub(1)?).is_some_and(|t| t.is("on"))
        {
            i += 1;
        } else {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = "\
CREATE TABLE [dbo].[Order Line](
    [Id] [int] IDENTITY(10,5) NOT NULL PRIMARY KEY CLUSTERED,
    Price money NOT NULL CONSTRAINT DF_P DEFAULT ((0)),
    Name nvarchar(50) COLLATE Latin1_General_CI_AS NULL,
    Total AS (Price * 2) PERSISTED,
    Ts sys.datetime2(7) DEFAULT sysutcdatetime(),
    CustomerId int REFERENCES sales.Customer(Id),
    CONSTRAINT UQ_Name UNIQUE NONCLUSTERED (Name ASC, Price DESC),
    CHECK (Price > 0)
) ON [PRIMARY]
GO
ALTER TABLE dbo.[Order Line] WITH CHECK ADD CONSTRAINT FK_X FOREIGN KEY(Name) REFERENCES dbo.N (Name)
GO
CREATE UNIQUE NONCLUSTERED INDEX IX_1 ON dbo.[Order Line](Name)
CREATE SEQUENCE dbo.S START WITH 1
GO
CREATE OR ALTER VIEW dbo.V AS SELECT 1 AS a; -- CREATE TABLE dbo.no(a int)
";

    #[test]
    fn a_sql_server_table_is_read_whole() {
        let p = parse_script(SCRIPT);
        assert!(p.skipped.is_empty());
        let t = p.catalog.table("dbo", "Order Line").unwrap();
        assert_eq!(t.columns.len(), 6);
        assert_eq!(t.columns[0].identity_seed, Some((10, 5)));
        assert_eq!(t.primary_key.as_ref().unwrap().columns, ["Id"]);
        assert_eq!(t.columns[1].default.as_deref(), Some("((0))"));
        assert_eq!(t.columns[2].ty.render(), "nvarchar(50)");
        assert!(t.columns[3].computed.is_some());
        assert_eq!(t.columns[4].ty.render(), "datetime2(7)");
        assert_eq!(t.columns[4].default.as_deref(), Some("sysutcdatetime()"));
        assert_eq!(t.uniques[0].columns, ["Name", "Price"]);
        assert_eq!(t.checks, ["(Price > 0)"]);
        let refs: Vec<&str> = t
            .foreign_keys
            .iter()
            .map(|f| f.ref_table.as_str())
            .collect();
        assert_eq!(refs, ["Customer", "N"]);
    }

    #[test]
    fn other_objects_and_modules_are_found() {
        let c = parse_script(SCRIPT).catalog;
        let kinds: Vec<&str> = c.others.iter().map(|o| o.kind.as_str()).collect();
        assert_eq!(kinds, ["INDEX", "SEQUENCE"]);
        assert_eq!(c.modules.len(), 1);
        assert_eq!(c.tables.len(), 1, "a table in a comment is not a table");
    }

    #[test]
    fn synapse_and_warehouse_options_are_read() {
        let c = parse_script(
            "CREATE TABLE a (x int) WITH (DISTRIBUTION = HASH(x), PARTITION (x RANGE RIGHT FOR VALUES (1)));\n\
             CREATE TABLE b (x int, y date) WITH (CLUSTER BY (y, x));",
        )
        .catalog;
        assert_eq!(c.tables[0].options, ["DISTRIBUTION", "PARTITION"]);
        assert_eq!(c.tables[1].cluster_by, ["y", "x"]);
    }

    #[test]
    fn a_table_from_a_select_is_listed_not_guessed() {
        let p = parse_script("CREATE TABLE dbo.c AS SELECT 1 AS a;");
        assert!(p.catalog.tables.is_empty());
        assert_eq!(p.skipped, ["CREATE TABLE dbo.c"]);
    }

    #[test]
    fn statements_that_change_a_table_are_read_or_listed() {
        let p = parse_script(
            "CREATE TABLE a (x int, y int);\n\
             ALTER TABLE a ADD CONSTRAINT PK_a PRIMARY KEY NONCLUSTERED (x) NOT ENFORCED, CONSTRAINT U UNIQUE (y);\n\
             ALTER TABLE a CHECK CONSTRAINT PK_a;",
        );
        assert!(p.skipped.is_empty(), "{:?}", p.skipped);
        assert_eq!(p.catalog.tables[0].uniques.len(), 1);
        let p = parse_script(
            "CREATE TABLE a (x int);\n\
             ALTER TABLE a ADD y int;\n\
             ALTER TABLE b DROP COLUMN x;\n\
             ALTER TABLE gone ADD CONSTRAINT U UNIQUE (y);\n\
             GRANT SELECT ON a TO [r]; GRANT CREATE TABLE TO [r];\n\
             DENY SELECT ON a TO [s];\n\
             CREATE SECURITY POLICY f ADD FILTER PREDICATE dbo.p(x) ON dbo.a;\n\
             CREATE TABLE c (x int);",
        );
        assert_eq!(
            p.skipped,
            [
                "ALTER TABLE dbo.a",
                "ALTER TABLE dbo.b",
                "ALTER TABLE dbo.gone",
                "GRANT",
                "DENY",
                "CREATE SECURITY POLICY"
            ]
        );
        assert_eq!(p.catalog.tables.len(), 2);
    }

    #[test]
    fn code_in_strings_and_alter_is_read() {
        // What SSMS writes when it checks for existing objects.
        let p = parse_script(
            "IF NOT EXISTS (SELECT * FROM sys.views)\n\
             EXEC dbo.sp_executesql @statement = N'CREATE VIEW [dbo].[v] AS SELECT ''a'' AS x'\n\
             GO\n\
             IF NOT EXISTS (SELECT * FROM sys.objects)\n\
             BEGIN\n\
             EXEC dbo.sp_executesql @statement = N'CREATE PROCEDURE [dbo].[p] AS'\n\
             END\n\
             GO\n\
             ALTER PROCEDURE [dbo].[p] AS CREATE TABLE dbo.staging (x int); DROP TABLE dbo.staging;\n\
             GO\n\
             EXEC ('CREATE FUNCTION dbo.f() RETURNS int AS BEGIN RETURN 1 END')\n\
             EXEC sys.sp_addextendedproperty @name = N'n', @value = N'v'",
        );
        assert!(p.skipped.is_empty(), "{:?}", p.skipped);
        assert!(p.catalog.tables.is_empty(), "a table in code is not read");
        assert!(!p.catalog.skipped_tables && !p.catalog.skipped_modules);
        let text = |name: &str| {
            let mut named = p.catalog.modules.iter().filter(|m| m.name == name);
            let found = named.next().and_then(|m| m.definition.as_deref());
            assert!(named.next().is_none(), "{name} is there once");
            found.unwrap_or_default()
        };
        assert_eq!(text("v"), "CREATE VIEW [dbo].[v] AS SELECT 'a' AS x");
        assert!(text("p").starts_with("CREATE PROCEDURE [dbo].[p] AS CREATE TABLE"));
        assert!(text("f").starts_with("CREATE FUNCTION"));
    }

    #[test]
    fn changes_that_are_not_read_are_listed() {
        let p = parse_script(
            "CREATE TABLE a (x int); CREATE TABLE b (x int)\n\
             DROP TABLE IF EXISTS dbo.a, dbo.unknown;\n\
             EXEC sp_rename 'dbo.b.x', 'y', 'COLUMN';\n\
             EXEC sp_executesql @sql;\n\
             EXEC ('CREATE VIEW ' + @name);\n\
             ALTER SCHEMA s TRANSFER dbo.b;\n\
             GO\nCREATE VIEW dbo.v AS SELECT 1 AS a\nGO\nDROP VIEW dbo.v",
        );
        assert_eq!(
            p.skipped,
            [
                "DROP TABLE dbo.a",
                "EXEC sp_rename dbo.b.x",
                "EXEC sp_executesql",
                "EXEC (…)",
                "ALTER SCHEMA s",
                "DROP VIEW dbo.v"
            ]
        );
        assert!(p.catalog.skipped_tables && p.catalog.skipped_modules);
    }

    #[test]
    fn a_drop_that_makes_room_is_not_listed() {
        let p = parse_script(
            "DROP TABLE IF EXISTS dbo.a\nDROP VIEW dbo.v\nDROP INDEX i ON dbo.a\nGO\n\
             CREATE TABLE dbo.a (x int)\nGO\nCREATE VIEW dbo.v AS SELECT 1 AS a\nGO\n\
             DROP TABLE dbo.a\nCREATE TABLE dbo.a (y int)",
        );
        assert!(p.skipped.is_empty(), "{:?}", p.skipped);
        assert!(!p.catalog.skipped_tables && !p.catalog.skipped_modules);
        assert_eq!(p.catalog.tables.len(), 1);
        assert_eq!(p.catalog.tables[0].columns[0].name, "y");
    }

    #[test]
    fn only_a_primary_key_in_the_table_makes_columns_not_null() {
        let t =
            parse_script("CREATE TABLE a (x int, y int, z int, PRIMARY KEY (x, y), UNIQUE (z))")
                .catalog
                .tables
                .remove(0);
        let nullable: Vec<bool> = t.columns.iter().map(|c| c.nullable).collect();
        assert_eq!(nullable, [false, false, true]);
    }

    #[test]
    fn broken_input_does_not_panic() {
        for sql in [
            "DROP",
            "DROP TABLE IF",
            "DROP TABLE a,",
            "ALTER",
            "ALTER VIEW",
            "ALTER SCHEMA",
            "EXEC",
            "EXEC (",
            "EXEC ('CREATE",
            "EXEC @r =",
            "EXEC sp_rename",
            "EXEC sp_executesql @stmt =",
            "CREATE",
            "CREATE TABLE",
            "CREATE TABLE a",
            "CREATE TABLE a (",
            "CREATE TABLE a (b",
            "CREATE TABLE a ()",
            "ALTER TABLE a ADD CONSTRAINT",
            "CREATE TABLE a (b int DEFAULT",
            "CREATE TABLE a (b int IDENTITY(",
            "CREATE OR",
            "CREATE TABLE a (CONSTRAINT x)",
            "CREATE TABLE a (b int CHECK",
            "CREATE TABLE a (b decimal(",
            "ALTER TABLE a ADD FOREIGN",
            "CREATE TABLE a (b int,,c int)",
        ] {
            parse_script(sql);
        }
    }

    #[test]
    fn script_files_are_read_in_the_encodings_ssms_writes() {
        let mut wide = vec![0xFF, 0xFE];
        wide.extend("SELECT 'é'".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode_script(&wide).unwrap(), "SELECT 'é'");
        assert_eq!(decode_script(b"\xEF\xBB\xBFGO").unwrap(), "GO");
        assert!(decode_script(&[0x53, 0xE9, 0x20]).is_err());
    }
}
