//! Corrections a person makes to a drafted plan. Each keeps the plan honest:
//! whatever stops being compared moves to a left-out list.

use super::catalog::Catalog;
use super::mapping::{find_table, map_columns, map_tables};
use super::plan::{ColumnPair, LeftOut, LeftOutReason, Plan, TableName};
use super::report::SideName;

/// Stop comparing a pair of tables.
pub fn leave_out(plan: &mut Plan, index: usize) {
    let pair = plan.tables.remove(index);
    let left_out = |table| LeftOut {
        table,
        reason: LeftOutReason::Excluded,
    };
    plan.source_left_out.push(left_out(pair.source));
    plan.target_left_out.push(left_out(pair.target));
}

/// Compare `source` with `target`, mapping their columns afresh. Whoever was
/// paired with either of them before is left without a partner. Returns the
/// position of the new pair.
pub fn pair_tables(
    plan: &mut Plan,
    catalogs: (&Catalog, &Catalog),
    source: &TableName,
    target: &TableName,
) -> Option<usize> {
    let pair = map_columns(
        find_table(catalogs.0, source)?,
        find_table(catalogs.1, target)?,
    );
    let without_partner = |table| LeftOut {
        table,
        reason: LeftOutReason::NoPartner,
    };
    let mut at = plan.tables.len();
    let mut index = 0;
    while index < plan.tables.len() {
        let same_source = plan.tables[index].source == *source;
        let same_target = plan.tables[index].target == *target;
        if !same_source && !same_target {
            index += 1;
            continue;
        }
        let old = plan.tables.remove(index);
        if same_source {
            at = index;
            if !same_target {
                plan.target_left_out.push(without_partner(old.target));
            }
        } else {
            plan.source_left_out.push(without_partner(old.source));
        }
    }
    plan.source_left_out.retain(|l| l.table != *source);
    plan.target_left_out.retain(|l| l.table != *target);
    let at = at.min(plan.tables.len());
    plan.tables.insert(at, pair);
    Some(at)
}

/// Check only the named schemas of one side; none means every one. Pairs that
/// fall out of it leave their partner without one, and tables that come back
/// into it are matched by name again. Everything else stays as corrected.
pub fn choose_schemas(
    plan: &mut Plan,
    catalogs: (&Catalog, &Catalog),
    side: SideName,
    schemas: Vec<String>,
) {
    let inside = |name: &TableName| schemas.is_empty() || schemas.contains(&name.schema);
    let without_partner = |table| LeftOut {
        table,
        reason: LeftOutReason::NoPartner,
    };
    let source = side == SideName::Source;
    for pair in std::mem::take(&mut plan.tables) {
        match (
            source,
            inside(if source { &pair.source } else { &pair.target }),
        ) {
            (_, true) => plan.tables.push(pair),
            (true, false) => plan.target_left_out.push(without_partner(pair.target)),
            (false, false) => plan.source_left_out.push(without_partner(pair.source)),
        }
    }
    let left_out = if source {
        &mut plan.source_left_out
    } else {
        &mut plan.target_left_out
    };
    left_out.retain(|l| inside(&l.table));

    // Tables this plan does not mention yet, and those free to go with them.
    let free = |catalog: &Catalog, is_source: bool| {
        let left_out = if is_source {
            &plan.source_left_out
        } else {
            &plan.target_left_out
        };
        let wanted = |name: &TableName| {
            let paired = plan
                .tables
                .iter()
                .any(|p| *(if is_source { &p.source } else { &p.target }) == *name);
            let excluded = left_out
                .iter()
                .any(|l| l.table == *name && l.reason == LeftOutReason::Excluded);
            !paired && !excluded && (is_source != source || inside(name))
        };
        Catalog {
            tables: catalog
                .tables
                .iter()
                .filter(|t| wanted(&t.name))
                .cloned()
                .collect(),
        }
    };
    let (a, b) = (free(catalogs.0, true), free(catalogs.1, false));
    let found = map_tables(&a, &b);
    for (list, catalog, new) in [
        (&mut plan.source_left_out, &a, found.source_left_out),
        (&mut plan.target_left_out, &b, found.target_left_out),
    ] {
        list.retain(|l| catalog.tables.iter().all(|t| t.name != l.table));
        list.extend(new);
    }
    plan.tables.extend(found.tables);
    if source {
        plan.source.schemas = schemas;
    } else {
        plan.target.schemas = schemas;
    }
}

/// Compare a source column with a target column, or with none.
pub fn pair_column(plan: &mut Plan, table: usize, source: &str, target: Option<&str>) {
    let pair = &mut plan.tables[table];
    let position = pair.columns.iter().position(|c| c.source == source);
    // The target column this source column had is free again.
    let compare_as = position.and_then(|at| {
        let old = pair.columns.remove(at);
        pair.skipped_target_columns.push(old.target);
        old.compare_as
    });
    pair.skipped_source_columns.retain(|c| c != source);
    let Some(target) = target else {
        pair.skipped_source_columns.push(source.to_string());
        pair.key.retain(|k| k != source);
        return;
    };
    // Another column may have been using the target.
    if let Some(at) = pair.columns.iter().position(|c| c.target == target) {
        let old = pair.columns.remove(at);
        pair.key.retain(|k| *k != old.source);
        pair.skipped_source_columns.push(old.source);
    }
    pair.skipped_target_columns.retain(|c| c != target);
    pair.columns.insert(
        position
            .unwrap_or(pair.columns.len())
            .min(pair.columns.len()),
        ColumnPair {
            source: source.to_string(),
            target: target.to_string(),
            compare_as,
        },
    );
}

/// Add a column to the key, or take it out.
pub fn toggle_key(plan: &mut Plan, table: usize, source: &str) {
    let pair = &mut plan.tables[table];
    if pair.key.iter().any(|k| k == source) {
        pair.key.retain(|k| k != source);
    } else if pair.columns.iter().any(|c| c.source == source) {
        pair.key.push(source.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::super::catalog::{Column, Table};
    use super::super::plan::{Endpoint, Limits, PLAN_VERSION};
    use super::super::rules::Tolerances;
    use super::super::types::{ColumnType, Dialect};
    use super::*;

    fn name(table: &str) -> TableName {
        TableName {
            schema: String::new(),
            table: table.into(),
        }
    }

    fn catalog(tables: &[&str]) -> Catalog {
        Catalog {
            tables: tables
                .iter()
                .map(|t| Table {
                    name: name(t),
                    columns: ["id", "a", "b"]
                        .iter()
                        .map(|c| Column {
                            name: (*c).into(),
                            ty: ColumnType::new(Dialect::Sqlite, "text", None, None, None),
                            nullable: false,
                            generated: false,
                        })
                        .collect(),
                    primary_key: Some(vec!["id".into()]),
                    unique_keys: vec![],
                })
                .collect(),
        }
    }

    fn plan(source: &Catalog, target: &Catalog) -> Plan {
        let side = |c: &str| Endpoint {
            connection: c.into(),
            database: None,
            schemas: vec![],
        };
        let found = super::super::mapping::map_tables(source, target);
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
            tables: found.tables,
            source_left_out: found.source_left_out,
            target_left_out: found.target_left_out,
        }
    }

    /// Every table is always in exactly one place.
    fn assert_all_accounted(plan: &Plan, source: &Catalog, target: &Catalog) {
        for t in &source.tables {
            let places = plan.tables.iter().filter(|p| p.source == t.name).count()
                + plan
                    .source_left_out
                    .iter()
                    .filter(|l| l.table == t.name)
                    .count();
            assert_eq!(places, 1, "{}", t.name);
        }
        for t in &target.tables {
            let places = plan.tables.iter().filter(|p| p.target == t.name).count()
                + plan
                    .target_left_out
                    .iter()
                    .filter(|l| l.table == t.name)
                    .count();
            assert_eq!(places, 1, "{}", t.name);
        }
    }

    #[test]
    fn repairing_tables_never_loses_one() {
        let (a, b) = (catalog(&["x", "y", "old"]), catalog(&["x", "y", "new"]));
        let mut p = plan(&a, &b);
        assert_eq!(p.tables.len(), 2);
        let at = pair_tables(&mut p, (&a, &b), &name("old"), &name("new")).unwrap();
        assert_eq!(p.tables[at].target, name("new"));
        assert_all_accounted(&p, &a, &b);
        // Take y's partner for x: y and the old x partner are left over.
        pair_tables(&mut p, (&a, &b), &name("x"), &name("y")).unwrap();
        assert_eq!(p.tables.len(), 2);
        assert_eq!(p.source_left_out[0].table, name("y"));
        assert_eq!(p.target_left_out[0].table, name("x"));
        assert_all_accounted(&p, &a, &b);
        leave_out(&mut p, 0);
        assert_all_accounted(&p, &a, &b);
        assert!(p.validate().is_ok());
    }

    #[test]
    fn leaving_out_a_schema_and_taking_it_back_loses_nothing() {
        let in_schemas = |names: &[(&str, &str)]| {
            let mut all = catalog(&names.iter().map(|n| n.1).collect::<Vec<_>>());
            for (table, (schema, _)) in all.tables.iter_mut().zip(names) {
                table.name.schema = (*schema).into();
            }
            all
        };
        let a = in_schemas(&[("app", "x"), ("app", "y"), ("hr", "z")]);
        let b = in_schemas(&[("public", "x"), ("public", "y"), ("public", "z")]);
        let mut p = plan(&a, &b);
        assert_eq!(p.tables.len(), 3);
        // A correction made before survives.
        leave_out(&mut p, 0);
        let before = p.clone();

        choose_schemas(&mut p, (&a, &b), SideName::Source, vec!["app".into()]);
        assert_eq!(p.source.schemas, ["app"]);
        assert_eq!(p.tables.len(), 1);
        assert!(p.source_left_out.iter().all(|l| l.table.schema == "app"));
        let alone = p.target_left_out.iter().find(|l| l.table.table == "z");
        assert_eq!(alone.unwrap().reason, LeftOutReason::NoPartner);

        choose_schemas(&mut p, (&a, &b), SideName::Source, vec![]);
        assert_all_accounted(&p, &a, &b);
        assert_eq!(p.tables, before.tables);
        assert_eq!(p.source_left_out, before.source_left_out);
        assert_eq!(p.source.schemas, before.source.schemas);
    }

    #[test]
    fn columns_can_be_swapped_and_dropped() {
        let (a, b) = (catalog(&["t"]), catalog(&["t"]));
        let mut p = plan(&a, &b);
        pair_column(&mut p, 0, "a", Some("b"));
        assert_eq!(p.tables[0].columns[1].target, "b");
        assert_eq!(p.tables[0].skipped_source_columns, ["b"]);
        assert_eq!(p.tables[0].skipped_target_columns, ["a"]);
        pair_column(&mut p, 0, "b", Some("a"));
        assert!(p.tables[0].skipped_source_columns.is_empty());
        assert!(p.tables[0].skipped_target_columns.is_empty());
        pair_column(&mut p, 0, "id", None);
        assert!(
            p.tables[0].key.is_empty(),
            "a dropped column cannot be a key"
        );
        assert!(p.validate().is_ok());
        toggle_key(&mut p, 0, "a");
        assert_eq!(p.tables[0].key, ["a"]);
        toggle_key(&mut p, 0, "a");
        toggle_key(&mut p, 0, "id");
        assert!(p.tables[0].key.is_empty());
    }
}
