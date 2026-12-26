//! What migrations lose besides rows: keys, constraints, indexes, required
//! columns, and automatic numbers that will collide.

use serde::{Deserialize, Serialize};

use super::catalog::{Catalog, ObjectKind, Sequence, TableObject};
use super::plan::{Plan, TableName, TablePair};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    PrimaryKeyMissing,
    UniqueMissing,
    ForeignKeyMissing,
    IndexMissing,
    /// Checks have no column list to match on every engine, so they are
    /// counted; the same goes for indexes on expressions or part of a table.
    FewerChecks,
    FewerSpecialIndexes,
    NullsNowAllowed,
    /// The source numbers rows itself and the target does not.
    AutomaticNumberMissing,
    /// The next automatic number already exists on the target.
    AutomaticNumberBehind,
    /// The position could not be read, so nothing is claimed.
    AutomaticNumberUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub kind: FindingKind,
    pub table: TableName,
    /// Name on the source, where the object has one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub object: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    /// Counts for the counted kinds; highest value and next number for the
    /// automatic numbers, unless a masking rule covers the column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_value: Option<String>,
}

impl Finding {
    /// Something was lost, rather than something that could not be read.
    pub fn is_problem(&self) -> bool {
        self.kind != FindingKind::AutomaticNumberUnknown
    }
}

/// An automatic number with the highest value in its column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumberPosition {
    pub sequence: Sequence,
    /// `None` when it could not be read; `Some(None)` for an empty column.
    pub highest: Option<Option<i128>>,
}

pub struct SideStructure<'a> {
    pub catalog: &'a Catalog,
    pub objects: &'a [TableObject],
    pub numbers: &'a [NumberPosition],
}

fn target_name<'a>(pair: &'a TablePair, column: &str) -> Option<&'a str> {
    pair.columns
        .iter()
        .find(|c| c.source == column)
        .map(|c| c.target.as_str())
}

fn same_columns(a: &[&str], b: &[String]) -> bool {
    let mut a = a.to_vec();
    let mut b: Vec<&str> = b.iter().map(String::as_str).collect();
    a.sort_unstable();
    b.sort_unstable();
    a == b
}

pub fn compare(plan: &Plan, source: &SideStructure, target: &SideStructure) -> Vec<Finding> {
    plan.tables
        .iter()
        .flat_map(|pair| compare_table(plan, pair, source, target))
        .collect()
}

fn compare_table(
    plan: &Plan,
    pair: &TablePair,
    source: &SideStructure,
    target: &SideStructure,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mine: Vec<&TableObject> = source
        .objects
        .iter()
        .filter(|o| o.table == pair.source)
        .collect();
    let theirs: Vec<&TableObject> = target
        .objects
        .iter()
        .filter(|o| o.table == pair.target)
        .collect();
    let finding = |kind, object: &str, columns: Vec<String>| Finding {
        kind,
        table: pair.target.clone(),
        object: object.to_string(),
        columns,
        source_value: None,
        target_value: None,
    };

    let mut seen = std::collections::HashSet::new();
    for object in &mine {
        // Oracle lists a unique constraint and its index; one is enough.
        if object.special
            || object.kind == ObjectKind::Check
            || !seen.insert((
                object.kind,
                object.columns.clone(),
                object.references.clone(),
            ))
        {
            continue;
        }
        // A key on a column that was not carried over is a column finding.
        let Some(columns) = object
            .columns
            .iter()
            .map(|c| target_name(pair, c))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let covers = |kinds: &[ObjectKind]| {
            theirs.iter().any(|o| {
                kinds.contains(&o.kind) && !o.special && same_columns(&columns, &o.columns)
            })
        };
        let kind = match object.kind {
            ObjectKind::PrimaryKey if !covers(&[ObjectKind::PrimaryKey]) => {
                FindingKind::PrimaryKeyMissing
            }
            ObjectKind::Unique if !covers(&[ObjectKind::Unique, ObjectKind::PrimaryKey]) => {
                FindingKind::UniqueMissing
            }
            // Any index starting with the same columns serves the same reads.
            ObjectKind::Index
                if !theirs.iter().any(|o| {
                    matches!(
                        o.kind,
                        ObjectKind::Index | ObjectKind::Unique | ObjectKind::PrimaryKey
                    ) && !o.special
                        && o.columns.len() >= columns.len()
                        && o.columns.iter().zip(&columns).all(|(a, b)| a == b)
                }) =>
            {
                FindingKind::IndexMissing
            }
            ObjectKind::ForeignKey if !foreign_key_found(plan, object, &columns, &theirs) => {
                FindingKind::ForeignKeyMissing
            }
            _ => continue,
        };
        findings.push(finding(
            kind,
            &object.name,
            columns.iter().map(|c| (*c).to_string()).collect(),
        ));
    }

    let count = |objects: &[&TableObject], f: &dyn Fn(&TableObject) -> bool| {
        objects.iter().filter(|o| f(o)).count()
    };
    for (kind, test) in [
        (
            FindingKind::FewerChecks,
            &(|o: &TableObject| o.kind == ObjectKind::Check) as &dyn Fn(&TableObject) -> bool,
        ),
        (FindingKind::FewerSpecialIndexes, &|o: &TableObject| {
            o.special
        }),
    ] {
        let (a, b) = (count(&mine, test), count(&theirs, test));
        if b < a {
            findings.push(Finding {
                source_value: Some(a.to_string()),
                target_value: Some(b.to_string()),
                ..finding(kind, "", Vec::new())
            });
        }
    }

    if let (Some(a), Some(b)) = (
        source.catalog.tables.iter().find(|t| t.name == pair.source),
        target.catalog.tables.iter().find(|t| t.name == pair.target),
    ) {
        let loosened: Vec<String> = pair
            .columns
            .iter()
            .filter(|c| {
                a.column(&c.source).is_some_and(|c| !c.nullable)
                    && b.column(&c.target).is_some_and(|c| c.nullable)
            })
            .map(|c| c.target.clone())
            .collect();
        if !loosened.is_empty() {
            findings.push(finding(FindingKind::NullsNowAllowed, "", loosened));
        }
    }

    findings.extend(compare_numbers(pair, source.numbers, target.numbers));
    findings
}

fn foreign_key_found(
    plan: &Plan,
    object: &TableObject,
    columns: &[&str],
    theirs: &[&TableObject],
) -> bool {
    let Some((parent, parent_columns)) = &object.references else {
        return true;
    };
    let parent_pair = plan.tables.iter().find(|p| p.source == *parent);
    theirs.iter().any(|o| {
        let Some((their_parent, their_columns)) = &o.references else {
            return false;
        };
        if o.kind != ObjectKind::ForeignKey || !same_columns(columns, &o.columns) {
            return false;
        }
        match parent_pair {
            Some(pair) => {
                pair.target.table == their_parent.table
                    && (parent_columns.is_empty()
                        || their_columns.is_empty()
                        || parent_columns
                            .iter()
                            .map(|c| target_name(pair, c))
                            .collect::<Option<Vec<_>>>()
                            .is_none_or(|c| same_columns(&c, their_columns)))
            }
            // The parent is outside the plan; the columns are all there is.
            None => true,
        }
    })
}

fn compare_numbers(
    pair: &TablePair,
    source: &[NumberPosition],
    target: &[NumberPosition],
) -> Vec<Finding> {
    let mut findings = Vec::new();
    let finding = |kind, column: &str| Finding {
        kind,
        table: pair.target.clone(),
        object: String::new(),
        columns: vec![column.to_string()],
        source_value: None,
        target_value: None,
    };
    for number in source.iter().filter(|n| n.sequence.table == pair.source) {
        let Some(column) = target_name(pair, &number.sequence.column) else {
            continue;
        };
        if !target
            .iter()
            .any(|n| n.sequence.table == pair.target && n.sequence.column == column)
        {
            findings.push(finding(FindingKind::AutomaticNumberMissing, column));
        }
    }
    for number in target.iter().filter(|n| n.sequence.table == pair.target) {
        let column = &number.sequence.column;
        match (number.sequence.next, number.highest) {
            (_, Some(None)) => {}
            // Counting down never meets a highest value.
            (Some(_), Some(Some(_))) if number.sequence.increment < 0 => {}
            (Some(next), Some(Some(highest))) if next > highest => {}
            (Some(next), Some(Some(highest))) => findings.push(Finding {
                source_value: Some(highest.to_string()),
                target_value: Some(next.to_string()),
                ..finding(FindingKind::AutomaticNumberBehind, column)
            }),
            _ => findings.push(finding(FindingKind::AutomaticNumberUnknown, column)),
        }
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::super::plan::{ColumnPair, Endpoint, Limits, PLAN_VERSION};
    use super::super::rules::Tolerances;
    use super::*;

    fn name(table: &str) -> TableName {
        TableName {
            schema: String::new(),
            table: table.into(),
        }
    }

    fn pair(source: &str, target: &str, columns: &[(&str, &str)]) -> TablePair {
        TablePair {
            source: name(source),
            target: name(target),
            columns: columns
                .iter()
                .map(|(a, b)| ColumnPair {
                    source: (*a).into(),
                    target: (*b).into(),
                    compare_as: None,
                })
                .collect(),
            key: vec![],
            skipped_source_columns: vec![],
            skipped_target_columns: vec![],
            tolerances: None,
        }
    }

    fn plan() -> Plan {
        let side = |c: &str| Endpoint {
            connection: c.into(),
            database: None,
            schemas: vec![],
        };
        Plan {
            version: PLAN_VERSION,
            name: String::new(),
            source: side("a"),
            target: side("b"),
            tolerances: Tolerances::default(),
            limits: Limits::default(),
            structure: true,
            server_checksums: true,
            values_in_report: true,
            accepted_unknowns: Vec::new(),
            tables: vec![
                pair("ORDERS", "orders", &[("ID", "id"), ("CUST", "customer_id")]),
                pair("CUSTOMERS", "customers", &[("ID", "id")]),
            ],
            source_left_out: vec![],
            target_left_out: vec![],
        }
    }

    fn object(table: &str, kind: ObjectKind, columns: &[&str]) -> TableObject {
        TableObject {
            table: name(table),
            kind,
            name: format!("{table}_{kind:?}"),
            columns: columns.iter().map(|c| (*c).into()).collect(),
            references: None,
            special: false,
        }
    }

    fn foreign(table: &str, column: &str, parent: &str, parent_column: &str) -> TableObject {
        TableObject {
            references: Some((name(parent), vec![parent_column.into()])),
            ..object(table, ObjectKind::ForeignKey, &[column])
        }
    }

    fn number(table: &str, next: Option<i128>, highest: Option<Option<i128>>) -> NumberPosition {
        NumberPosition {
            sequence: Sequence {
                table: name(table),
                column: if table == "ORDERS" { "ID" } else { "id" }.into(),
                next,
                increment: 1,
                sequence: None,
            },
            highest,
        }
    }

    fn kinds(
        source: &[TableObject],
        target: &[TableObject],
        a: &[NumberPosition],
        b: &[NumberPosition],
    ) -> Vec<FindingKind> {
        let empty = Catalog::default();
        compare(
            &plan(),
            &SideStructure {
                catalog: &empty,
                objects: source,
                numbers: a,
            },
            &SideStructure {
                catalog: &empty,
                objects: target,
                numbers: b,
            },
        )
        .into_iter()
        .map(|f| f.kind)
        .collect()
    }

    #[test]
    fn renamed_objects_on_the_same_columns_are_found() {
        let source = [
            object("ORDERS", ObjectKind::PrimaryKey, &["ID"]),
            object("ORDERS", ObjectKind::Index, &["CUST"]),
            foreign("ORDERS", "CUST", "CUSTOMERS", "ID"),
        ];
        let target = [
            object("orders", ObjectKind::PrimaryKey, &["id"]),
            object("orders", ObjectKind::Index, &["customer_id", "id"]),
            foreign("orders", "customer_id", "customers", "id"),
        ];
        assert_eq!(kinds(&source, &target, &[], &[]), []);
        assert_eq!(
            kinds(&source, &[], &[], &[]),
            [
                FindingKind::PrimaryKeyMissing,
                FindingKind::IndexMissing,
                FindingKind::ForeignKeyMissing
            ]
        );
        // A foreign key to the wrong table is not the same foreign key.
        let wrong = [
            target[0].clone(),
            target[1].clone(),
            foreign("orders", "customer_id", "orders", "id"),
        ];
        assert_eq!(
            kinds(&source, &wrong, &[], &[]),
            [FindingKind::ForeignKeyMissing]
        );
    }

    #[test]
    fn an_index_in_another_column_order_is_missing() {
        let source = [object("ORDERS", ObjectKind::Index, &["CUST", "ID"])];
        let target = [object("orders", ObjectKind::Index, &["id", "customer_id"])];
        assert_eq!(
            kinds(&source, &target, &[], &[]),
            [FindingKind::IndexMissing]
        );
    }

    #[test]
    fn a_number_that_will_collide_is_found() {
        let source = [number("ORDERS", Some(101), Some(Some(100)))];
        let check = |target: NumberPosition| kinds(&[], &[], &source, &[target]);
        assert_eq!(check(number("orders", Some(101), Some(Some(100)))), []);
        assert_eq!(
            check(number("orders", Some(1), Some(Some(100)))),
            [FindingKind::AutomaticNumberBehind]
        );
        assert_eq!(
            check(number("orders", Some(100), Some(Some(100)))),
            [FindingKind::AutomaticNumberBehind]
        );
        assert_eq!(check(number("orders", Some(1), Some(None))), []);
        // Not readable is never reported as fine.
        assert_eq!(
            check(number("orders", None, Some(Some(100)))),
            [FindingKind::AutomaticNumberUnknown]
        );
        assert_eq!(
            check(number("orders", Some(5), None)),
            [FindingKind::AutomaticNumberUnknown]
        );
        assert_eq!(
            kinds(&[], &[], &source, &[]),
            [FindingKind::AutomaticNumberMissing]
        );
    }
}
