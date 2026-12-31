//! What each view, function and procedure uses, found by reading its text.
//! Parsing misses names built at run time, so every row says where it comes
//! from and dynamic SQL is reported.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::catalog::{Catalog, ModuleKind};
use super::token::{Token, name_at, skip_group, tokens};

/// How a reference was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Source {
    /// Read from the object's text by SQLLY.
    Parsed,
    /// A declared foreign key.
    ForeignKey,
    /// A row of `sys.sql_expression_dependencies`.
    Catalog,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Use {
    Reads,
    Writes,
    Runs,
    Refers,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Dependency {
    /// `schema.name`.
    pub from: String,
    /// `schema.name`, or `database.schema.name` for another item.
    pub to: String,
    pub how: Use,
    pub source: Source,
    /// The target is in this catalog.
    pub found: bool,
}

/// What [`references`] read in one definition.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct References {
    /// Name parts and how they are used.
    pub names: BTreeSet<(Vec<String>, Use)>,
    /// The text runs SQL it builds, which cannot be read here.
    pub dynamic_sql: bool,
}

/// Names that stand for something in the same text: an alias and its table,
/// or a common table expression (`None`).
type Aliases = BTreeMap<String, Option<Vec<String>>>;

/// Words that end a table reference instead of naming its alias.
const NOT_ALIAS: &[&str] = &[
    "where",
    "join",
    "inner",
    "left",
    "right",
    "full",
    "cross",
    "outer",
    "on",
    "group",
    "order",
    "having",
    "union",
    "except",
    "intersect",
    "with",
    "set",
    "values",
    "select",
    "when",
    "using",
    "option",
    "for",
    "pivot",
    "unpivot",
    "tablesample",
    "go",
    "begin",
    "end",
    "if",
    "else",
    "insert",
    "update",
    "delete",
    "merge",
    "exec",
    "execute",
    "declare",
    "return",
    "window",
    "while",
    "create",
    "drop",
    "truncate",
    "default",
    "output",
    "as",
];

pub fn references(definition: &str) -> References {
    let t = tokens(definition);
    let mut out = References::default();
    let mut local: Aliases = common_table_expressions(&t)
        .into_iter()
        .map(|name| (name, None))
        .collect();
    let mut found: Vec<(Vec<String>, Use)> = Vec::new();
    let mut i = 0;
    while i < t.len() {
        let previous = i.checked_sub(1).and_then(|p| t.get(p));
        let token = &t[i];
        let how = if token.is("from") {
            let distinct = previous.is_some_and(|p| p.is("distinct"));
            let deleted = previous.is_some_and(|p| p.is("delete"));
            match (distinct, deleted) {
                (true, _) => None,
                (_, true) => Some(Use::Writes),
                _ => Some(Use::Reads),
            }
        } else if token.is_any(&["join", "apply", "using"]) {
            Some(Use::Reads)
        } else if token.is("into") {
            Some(Use::Writes)
        } else if token.is("update") {
            // UPDATE STATISTICS names a table, but changes no rows.
            (!t.get(i + 1).is_some_and(|n| n.is("statistics"))).then_some(Use::Writes)
        } else if token.is_any(&["delete", "merge", "insert"]) {
            let named = t
                .get(i + 1)
                .is_some_and(|n| n.is_name() && !n.is_any(&["from", "into", "top"]));
            named.then_some(Use::Writes)
        } else if token.is("table") && previous.is_some_and(|p| p.is("truncate")) {
            Some(Use::Writes)
        } else if token.is_any(&["exec", "execute"]) {
            let next = t.get(i + 1);
            if next.is_some_and(|n| n.is_sign('(') || n.is("sp_executesql")) {
                out.dynamic_sql = true;
                None
            } else if next.is_some_and(|n| n.is("as")) {
                None
            } else {
                Some(Use::Runs)
            }
        } else {
            None
        };
        let Some(how) = how else {
            i += 1;
            continue;
        };
        i = read_names(&t, i + 1, how, token.is("from"), &mut found, &mut local);
    }
    // Scalar functions are called with their schema: dbo.f(…).
    for i in 0..t.len() {
        if i > 0 && t[i - 1].is_sign('.') {
            continue;
        }
        if let Some((parts, next)) = name_at(&t, i)
            && parts.len() >= 2
            && t.get(next).is_some_and(|n| n.is_sign('('))
            && !local.contains_key(&parts[0].to_lowercase())
            && !found.iter().any(|(p, _)| *p == parts)
        {
            // Not `INSERT INTO dbo.t (…)`, which is in `found` already.
            found.push((parts, Use::Runs));
        }
    }
    for (mut parts, how) in found {
        // UPDATE x … FROM dbo.t AS x writes dbo.t.
        if parts.len() == 1
            && how == Use::Writes
            && let Some(Some(table)) = local.get(&parts[0].to_lowercase())
        {
            parts = table.clone();
        }
        let first = &parts[0];
        let hidden = first.starts_with('@')
            || first.starts_with('#')
            || (parts.len() == 1 && local.contains_key(&first.to_lowercase()))
            || (parts.len() == 1 && first.to_lowercase().starts_with("sp_"))
            || parts.len() > 4
            || parts.last().is_none_or(|p| p.is_empty())
            || parts.iter().rev().nth(1).is_some_and(|s| {
                s.eq_ignore_ascii_case("sys") || s.eq_ignore_ascii_case("information_schema")
            });
        if !hidden {
            out.names.insert((parts, how));
        }
    }
    out
}

fn common_table_expressions(t: &[Token]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for i in 0..t.len() {
        // WITH name [(cols)] AS (    or    , name [(cols)] AS (
        if !(t[i].is("with") || t[i].is_sign(',')) || !t.get(i + 1).is_some_and(|n| n.is_name()) {
            continue;
        }
        let mut next = i + 2;
        if t.get(next).is_some_and(|n| n.is_sign('(')) {
            next = skip_group(t, next);
        }
        if t.get(next).is_some_and(|n| n.is("as"))
            && t.get(next + 1).is_some_and(|n| n.is_sign('('))
        {
            out.insert(t[i + 1].text.to_lowercase());
        }
    }
    out
}

/// Reads the name at `i`, its alias, and after `FROM` the names behind
/// commas. Returns where to go on, never past an opening `(` that may hold
/// a query.
fn read_names(
    t: &[Token],
    mut i: usize,
    how: Use,
    list: bool,
    found: &mut Vec<(Vec<String>, Use)>,
    local: &mut Aliases,
) -> usize {
    // EXEC @result = dbo.p
    if how == Use::Runs
        && t.get(i).is_some_and(|n| n.text.starts_with('@'))
        && t.get(i + 1).is_some_and(|n| n.is_sign('='))
    {
        i += 2;
    }
    loop {
        // DELETE TOP (n) FROM and UPDATE TOP (n) t
        if t.get(i).is_some_and(|n| n.is("top")) {
            i += 1;
            if t.get(i).is_some_and(|n| n.is_sign('(')) {
                i = skip_group(t, i);
            }
        }
        if t.get(i).is_none_or(|n| n.is_any(NOT_ALIAS)) {
            return i;
        }
        let Some((parts, next)) = name_at(t, i) else {
            return i;
        };
        i = next;
        // OPENROWSET(…), OPENJSON(…), STRING_SPLIT(…): built in.
        let built_in =
            how == Use::Reads && parts.len() == 1 && t.get(i).is_some_and(|n| n.is_sign('('));
        if !built_in {
            found.push((parts.clone(), how));
        }
        if how == Use::Runs || (how == Use::Writes && !list) {
            return i;
        }
        if t.get(i).is_some_and(|n| n.is_sign('(')) {
            // A table function: its arguments may hold names, but no FROM
            // of this list. The caller still scans inside.
            return i;
        }
        if t.get(i).is_some_and(|n| n.is("as")) {
            i += 1;
        }
        if let Some(alias) = t.get(i)
            && alias.is_name()
            && !alias.is_any(NOT_ALIAS)
        {
            local.insert(alias.text.to_lowercase(), Some(parts));
            i += 1;
        }
        if t.get(i).is_some_and(|n| n.is("with")) && t.get(i + 1).is_some_and(|n| n.is_sign('(')) {
            i = skip_group(t, i + 1);
        }
        if !(list && t.get(i).is_some_and(|n| n.is_sign(','))) {
            return i;
        }
        i += 1;
    }
}

/// Every dependency in the catalog, and the objects whose text builds SQL at
/// run time or cannot be read, so their rows are not complete.
pub fn dependencies(catalog: &Catalog) -> (Vec<Dependency>, Vec<String>) {
    let mut out: BTreeMap<(String, String, Use), Dependency> = BTreeMap::new();
    let mut incomplete = Vec::new();
    let mut add = |d: Dependency| {
        out.entry((d.from.to_lowercase(), d.to.to_lowercase(), d.how))
            .or_insert(d);
    };
    for m in &catalog.modules {
        let from = m.full_name();
        let Some(text) = &m.definition else {
            incomplete.push(from);
            continue;
        };
        let refs = references(text);
        if refs.dynamic_sql {
            incomplete.push(from.clone());
        }
        for (parts, how) in refs.names {
            let name = parts.last().cloned().unwrap_or_default();
            let schema = parts
                .len()
                .checked_sub(2)
                .map(|ix| parts[ix].clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "dbo".into());
            let (to, found) = match parts.len() {
                0..=2 => (
                    format!("{schema}.{name}"),
                    catalog.has_object(&schema, &name),
                ),
                _ => (format!("{}.{schema}.{name}", parts[parts.len() - 3]), false),
            };
            // A module's own header names itself.
            if to.eq_ignore_ascii_case(&from) {
                continue;
            }
            // `x.method(…)` on an alias or type is not a known function.
            if how == Use::Runs && !found && m.kind != ModuleKind::Procedure {
                continue;
            }
            add(Dependency {
                from: from.clone(),
                to,
                how,
                source: Source::Parsed,
                found,
            });
        }
    }
    for t in &catalog.tables {
        for f in t.foreign_keys.iter().filter(|f| !f.ref_table.is_empty()) {
            add(Dependency {
                from: t.full_name(),
                to: format!("{}.{}", f.ref_schema, f.ref_table),
                how: Use::Refers,
                source: Source::ForeignKey,
                found: catalog.table(&f.ref_schema, &f.ref_table).is_some(),
            });
        }
    }
    let parsed: BTreeSet<(String, String)> = out
        .keys()
        .map(|(from, to, _)| (from.clone(), to.clone()))
        .collect();
    for (from, to) in &catalog.catalog_references {
        if parsed.contains(&(from.to_lowercase(), to.to_lowercase())) {
            continue;
        }
        let found = to
            .split_once('.')
            .is_some_and(|(s, n)| catalog.has_object(s, n));
        out.entry((from.to_lowercase(), to.to_lowercase(), Use::Refers))
            .or_insert(Dependency {
                from: from.clone(),
                to: to.clone(),
                how: Use::Refers,
                source: Source::Catalog,
                found,
            });
    }
    (out.into_values().collect(), incomplete)
}

/// Modules in an order where each comes after what it uses, and the names of
/// those in a cycle (which come last).
pub fn module_order(catalog: &Catalog) -> (Vec<usize>, Vec<String>) {
    let names: BTreeMap<String, usize> = catalog
        .modules
        .iter()
        .enumerate()
        .map(|(ix, m)| (m.full_name().to_lowercase(), ix))
        .collect();
    let mut needs: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); catalog.modules.len()];
    for d in dependencies(catalog).0 {
        if let (Some(&from), Some(&to)) = (
            names.get(&d.from.to_lowercase()),
            names.get(&d.to.to_lowercase()),
        ) && from != to
        {
            needs[from].insert(to);
        }
    }
    let mut order: Vec<usize> = Vec::new();
    let mut left: BTreeSet<usize> = (0..catalog.modules.len()).collect();
    loop {
        let ready: Vec<usize> = left
            .iter()
            .copied()
            .filter(|ix| needs[*ix].is_disjoint(&left))
            .collect();
        if ready.is_empty() {
            break;
        }
        for ix in ready {
            left.remove(&ix);
            order.push(ix);
        }
    }
    let cycle: Vec<String> = left
        .iter()
        .map(|ix| catalog.modules[*ix].full_name())
        .collect();
    order.extend(left);
    (order, cycle)
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse_script;
    use super::*;

    fn names(sql: &str) -> Vec<(String, Use)> {
        references(sql)
            .names
            .into_iter()
            .map(|(p, u)| (p.join("."), u))
            .collect()
    }

    #[test]
    fn reads_writes_and_calls_are_told_apart() {
        let got = names(
            "CREATE PROCEDURE dbo.p AS BEGIN
             WITH c AS (SELECT * FROM dbo.a) INSERT INTO dbo.t (x) SELECT x FROM c, dbo.b AS q LEFT JOIN [other].[dbo].[d] d ON 1 = 1;
             UPDATE q SET x = 1 FROM dbo.b q; DELETE FROM dbo.e; EXEC @r = dbo.run2; TRUNCATE TABLE dbo.z;
             SELECT dbo.f(x) FROM #tmp; SELECT 'FROM dbo.no' FROM @v; SELECT 1 FROM OPENJSON(@j);
             END",
        );
        let want = [
            ("dbo.a", Use::Reads),
            ("dbo.b", Use::Reads),
            ("dbo.b", Use::Writes),
            ("dbo.e", Use::Writes),
            ("dbo.f", Use::Runs),
            ("dbo.run2", Use::Runs),
            ("dbo.t", Use::Writes),
            ("dbo.z", Use::Writes),
            ("other.dbo.d", Use::Reads),
        ];
        let want: Vec<(String, Use)> = want.iter().map(|(n, u)| (n.to_string(), *u)).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn merge_and_derived_tables_are_read() {
        let got = names(
            "MERGE INTO dbo.t AS x USING (SELECT * FROM dbo.s) AS y ON x.a = y.a WHEN MATCHED THEN UPDATE SET a = 1;",
        );
        assert_eq!(
            got,
            [
                ("dbo.s".to_string(), Use::Reads),
                ("dbo.t".to_string(), Use::Writes)
            ]
        );
    }

    #[test]
    fn dynamic_sql_is_reported_as_a_gap() {
        assert!(references("EXEC sp_executesql @s").dynamic_sql);
        assert!(references("EXEC (@s)").dynamic_sql);
        assert!(!references("EXEC dbo.p").dynamic_sql);
    }

    #[test]
    fn modules_come_after_what_they_use() {
        let c = parse_script(
            "CREATE VIEW dbo.a AS SELECT * FROM dbo.b\nGO\nCREATE VIEW dbo.b AS SELECT * FROM dbo.t\nGO\nCREATE TABLE dbo.t (x int)",
        )
        .catalog;
        let (order, cycle) = module_order(&c);
        assert_eq!(order, [1, 0]);
        assert!(cycle.is_empty());
        let (deps, gaps) = dependencies(&c);
        assert!(gaps.is_empty());
        assert!(deps.iter().all(|d| d.found && d.source == Source::Parsed));
    }

    #[test]
    fn a_cycle_ends_and_is_named() {
        let c =
            parse_script("CREATE PROC dbo.a AS EXEC dbo.b\nGO\nCREATE PROC dbo.b AS EXEC dbo.a")
                .catalog;
        let (order, cycle) = module_order(&c);
        assert_eq!(order.len(), 2);
        assert_eq!(cycle, ["dbo.a", "dbo.b"]);
    }

    #[test]
    fn a_catalog_row_adds_only_what_parsing_missed() {
        let mut c = parse_script("CREATE VIEW dbo.a AS SELECT * FROM dbo.t").catalog;
        c.catalog_references = vec![
            ("dbo.a".into(), "dbo.t".into()),
            ("dbo.a".into(), "dbo.u".into()),
        ];
        let (deps, _) = dependencies(&c);
        let sources: Vec<Source> = deps.iter().map(|d| d.source).collect();
        assert_eq!(sources, [Source::Parsed, Source::Catalog]);
    }
}
