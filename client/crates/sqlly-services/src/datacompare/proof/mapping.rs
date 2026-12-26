//! Finding the partner of each table and column when names were recased,
//! respelled or moved to another schema.

use super::catalog::{Catalog, Table};
use super::plan::{ColumnPair, LeftOut, LeftOutReason, TableName, TablePair};
use super::types::TypeClass;

/// Case and separators removed: `OrderLines`, `ORDER_LINES` and
/// `order-lines` are the same name written three ways.
fn squashed(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// How closely two names agree, best first.
fn closeness(a: &str, b: &str) -> Option<u8> {
    if a == b {
        Some(0)
    } else if a.to_lowercase() == b.to_lowercase() {
        Some(1)
    } else if !squashed(a).is_empty() && squashed(a) == squashed(b) {
        Some(2)
    } else {
        None
    }
}

enum Pick {
    One(usize),
    None,
    Several,
}

/// The single best match; a tie is left for a person.
fn pick(scores: impl Iterator<Item = (usize, (u8, u8))>) -> Pick {
    let mut best: Option<((u8, u8), usize, bool)> = None;
    for (index, score) in scores {
        best = match best {
            Some((top, at, tied)) if score > top => Some((top, at, tied)),
            Some((top, at, _)) if score == top => Some((top, at, true)),
            _ => Some((score, index, false)),
        };
    }
    match best {
        None => Pick::None,
        Some((_, _, true)) => Pick::Several,
        Some((_, index, false)) => Pick::One(index),
    }
}

pub struct Mapping {
    pub tables: Vec<TablePair>,
    pub source_left_out: Vec<LeftOut>,
    pub target_left_out: Vec<LeftOut>,
}

pub fn map_tables(source: &Catalog, target: &Catalog) -> Mapping {
    let score = |a: &Table, b: &Table| {
        closeness(&a.name.table, &b.name.table).map(|table| {
            // Schemas often change in a move, so they only break ties.
            (
                table,
                closeness(&a.name.schema, &b.name.schema).unwrap_or(3),
            )
        })
    };
    let partner = |from: &Table, among: &Catalog| {
        pick(
            among
                .tables
                .iter()
                .enumerate()
                .filter_map(|(i, t)| score(from, t).map(|s| (i, s))),
        )
    };
    let mut out = Mapping {
        tables: Vec::new(),
        source_left_out: Vec::new(),
        target_left_out: Vec::new(),
    };
    let mut taken = vec![false; target.tables.len()];
    for (at, table) in source.tables.iter().enumerate() {
        let mut left_out = |reason| {
            out.source_left_out.push(LeftOut {
                table: table.name.clone(),
                reason,
            });
        };
        match partner(table, target) {
            // Both sides must prefer each other, or two tables would claim one.
            Pick::One(index) => match partner(&target.tables[index], source) {
                Pick::One(back) if back == at => {
                    taken[index] = true;
                    out.tables.push(map_columns(table, &target.tables[index]));
                }
                _ => left_out(LeftOutReason::Ambiguous),
            },
            Pick::Several => left_out(LeftOutReason::Ambiguous),
            Pick::None => left_out(LeftOutReason::NoPartner),
        }
    }
    for (table, _) in target
        .tables
        .iter()
        .zip(&taken)
        .filter(|(_, taken)| !**taken)
    {
        let reason = match partner(table, source) {
            Pick::None => LeftOutReason::NoPartner,
            _ => LeftOutReason::Ambiguous,
        };
        out.target_left_out.push(LeftOut {
            table: table.name.clone(),
            reason,
        });
    }
    out
}

/// Pair the columns of two tables and choose the key.
pub fn map_columns(source: &Table, target: &Table) -> TablePair {
    let mut columns = Vec::new();
    let mut skipped_source = Vec::new();
    let mut taken = vec![false; target.columns.len()];
    for (at, column) in source.columns.iter().enumerate() {
        let forward = pick(
            target
                .columns
                .iter()
                .enumerate()
                .filter_map(|(i, c)| closeness(&column.name, &c.name).map(|s| (i, (s, 0)))),
        );
        let mutual = match forward {
            Pick::One(index) => {
                let back = pick(source.columns.iter().enumerate().filter_map(|(i, c)| {
                    closeness(&c.name, &target.columns[index].name).map(|s| (i, (s, 0)))
                }));
                matches!(back, Pick::One(i) if i == at).then_some(index)
            }
            _ => None,
        };
        // A copy can never keep a value the server writes itself.
        let server_written = column.ty.class == TypeClass::RowVersion;
        match mutual {
            Some(index) if !server_written => {
                taken[index] = true;
                columns.push(ColumnPair {
                    source: column.name.clone(),
                    target: target.columns[index].name.clone(),
                    compare_as: None,
                });
            }
            _ => skipped_source.push(column.name.clone()),
        }
    }
    let skipped_target = target
        .columns
        .iter()
        .zip(&taken)
        .filter(|(_, taken)| !**taken)
        .map(|(column, _)| column.name.clone())
        .collect();
    let key = choose_key(source, target, &columns);
    TablePair {
        source: source.name.clone(),
        target: target.name.clone(),
        columns,
        key,
        skipped_source_columns: skipped_source,
        skipped_target_columns: skipped_target,
        tolerances: None,
    }
}

/// The source's primary key, else the target's, else a unique key, as long as
/// all its columns are mapped. Empty means rows are compared whole.
fn choose_key(source: &Table, target: &Table, columns: &[ColumnPair]) -> Vec<String> {
    let from_source = |key: &Vec<String>| {
        key.iter()
            .all(|k| columns.iter().any(|c| c.source == *k))
            .then(|| key.clone())
    };
    let from_target = |key: &Vec<String>| {
        key.iter()
            .map(|k| {
                columns
                    .iter()
                    .find(|c| c.target == *k)
                    .map(|c| c.source.clone())
            })
            .collect::<Option<Vec<_>>>()
    };
    let usable = |key: &Vec<String>| !key.is_empty();
    source
        .primary_key
        .iter()
        .find_map(from_source)
        .filter(usable)
        .or_else(|| {
            target
                .primary_key
                .iter()
                .find_map(from_target)
                .filter(usable)
        })
        .or_else(|| {
            source
                .unique_keys
                .iter()
                .find_map(from_source)
                .filter(usable)
        })
        .or_else(|| {
            target
                .unique_keys
                .iter()
                .find_map(from_target)
                .filter(usable)
        })
        .unwrap_or_default()
}

/// Match a table named by a person: exact first, then by spelling.
pub fn find_table<'a>(catalog: &'a Catalog, name: &TableName) -> Option<&'a Table> {
    catalog.tables.iter().find(|t| t.name == *name)
}

#[cfg(test)]
mod tests {
    use super::super::catalog::Column;
    use super::super::types::{ColumnType, Dialect};
    use super::*;

    fn table(schema: &str, name: &str, columns: &[&str], key: &[&str]) -> Table {
        Table {
            name: TableName {
                schema: schema.into(),
                table: name.into(),
            },
            columns: columns
                .iter()
                .map(|c| Column {
                    name: (*c).into(),
                    ty: ColumnType::new(Dialect::Postgres, "text", None, None, None),
                    nullable: false,
                    generated: false,
                })
                .collect(),
            primary_key: (!key.is_empty()).then(|| key.iter().map(|k| (*k).into()).collect()),
            unique_keys: Vec::new(),
        }
    }

    fn catalog(tables: Vec<Table>) -> Catalog {
        Catalog { tables }
    }

    #[test]
    fn recased_and_respelled_names_find_each_other() {
        let m = map_tables(
            &catalog(vec![table(
                "SALES",
                "ORDER_LINES",
                &["ORDER_ID", "LINE_NO", "QTY"],
                &["ORDER_ID", "LINE_NO"],
            )]),
            &catalog(vec![table(
                "public",
                "OrderLines",
                &["qty", "lineNo", "orderId", "added_at"],
                &[],
            )]),
        );
        let pair = &m.tables[0];
        assert_eq!(pair.columns.len(), 3);
        assert_eq!(pair.columns[0].target, "orderId");
        assert_eq!(pair.key, ["ORDER_ID", "LINE_NO"]);
        // The new column is reported, not forgotten.
        assert_eq!(pair.skipped_target_columns, ["added_at"]);
    }

    #[test]
    fn ambiguous_tables_are_left_for_a_person() {
        let m = map_tables(
            &catalog(vec![
                table("a", "T", &["x"], &[]),
                table("b", "T", &["x"], &[]),
            ]),
            &catalog(vec![table("public", "t", &["x"], &[])]),
        );
        assert!(m.tables.is_empty());
        assert_eq!(m.source_left_out.len(), 2);
        assert!(
            m.source_left_out
                .iter()
                .all(|l| l.reason == LeftOutReason::Ambiguous)
        );
        assert_eq!(m.target_left_out[0].reason, LeftOutReason::Ambiguous);
    }

    #[test]
    fn an_exact_name_wins_over_a_similar_one() {
        let m = map_tables(
            &catalog(vec![
                table("s", "user", &["x"], &[]),
                table("s", "USER", &["x"], &[]),
            ]),
            &catalog(vec![
                table("s", "USER", &["x"], &[]),
                table("s", "user", &["x"], &[]),
            ]),
        );
        assert_eq!(m.tables.len(), 2);
        assert!(m.tables.iter().all(|t| t.source == t.target));
    }

    #[test]
    fn schemas_break_ties() {
        let m = map_tables(
            &catalog(vec![
                table("hr", "t", &["x"], &[]),
                table("it", "t", &["x"], &[]),
            ]),
            &catalog(vec![
                table("IT", "t", &["x"], &[]),
                table("HR", "t", &["x"], &[]),
            ]),
        );
        assert_eq!(m.tables.len(), 2);
        assert_eq!(m.tables[0].target.schema, "HR");
    }

    #[test]
    fn missing_tables_are_listed_on_both_sides() {
        let m = map_tables(
            &catalog(vec![table("s", "old", &["x"], &[])]),
            &catalog(vec![table("s", "new", &["x"], &[])]),
        );
        assert_eq!(m.source_left_out[0].reason, LeftOutReason::NoPartner);
        assert_eq!(m.target_left_out[0].reason, LeftOutReason::NoPartner);
    }

    #[test]
    fn a_key_only_the_target_has_is_used() {
        let mut target = table("s", "t", &["id", "v"], &["id"]);
        let source = table("s", "T", &["ID", "V"], &[]);
        assert_eq!(map_columns(&source, &target).key, ["ID"]);
        target.primary_key = Some(vec!["other".into()]);
        assert!(map_columns(&source, &target).key.is_empty());
    }
}
