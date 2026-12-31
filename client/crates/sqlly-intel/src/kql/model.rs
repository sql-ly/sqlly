//! Builds a [`KqlSchema`] from the data model the explorer loads for a Kusto
//! connection (`MetadataDialect::Kusto` fills the shared `ModelSnapshot`:
//! the database is the namespace, columns carry KQL type names).

use sqlly_lang::sqlmodel::{ModelSnapshot, ObjectBody, ObjectKind};

use super::schema::{KqlColumn, KqlEntityKind, KqlSchema, KqlTable, KqlType};

/// The tables, materialized views, external tables and stored functions of
/// `database` (every database in the snapshot when `None`), with their
/// columns and types, sorted by name.
pub fn schema_from_model(snapshot: &ModelSnapshot, database: Option<&str>) -> KqlSchema {
    let mut tables = Vec::new();
    for entry in snapshot.objects() {
        if let Some(db) = database {
            let in_db = |name: Option<&str>| name.is_some_and(|n| n.eq_ignore_ascii_case(db));
            let r = &entry.reference;
            let ns = r.namespace.as_ref().map(|n| n.spelling());
            let cat = r.catalog.as_ref().map(|n| n.spelling());
            if (ns.is_some() || cat.is_some()) && !in_db(ns) && !in_db(cat) {
                continue;
            }
        }
        let kind = match entry.kind {
            ObjectKind::Table => KqlEntityKind::Table,
            ObjectKind::MaterializedView => KqlEntityKind::MaterializedView,
            ObjectKind::View => KqlEntityKind::ExternalTable,
            ObjectKind::Function | ObjectKind::TableFunction | ObjectKind::ScalarFunction => {
                KqlEntityKind::Function
            }
            _ => continue,
        };
        let col = |c: &sqlly_lang::sqlmodel::ColumnDef| {
            KqlColumn::new(
                c.name.spelling(),
                c.ty.as_ref()
                    .map_or(KqlType::Unknown, |t| KqlType::parse(&t.native)),
            )
        };
        let mut table = KqlTable::new(entry.reference.name.spelling(), Vec::new());
        table.kind = kind;
        match &entry.body {
            ObjectBody::Table(body) => {
                table.columns = body.columns.iter().map(col).collect();
                table.description = body.descriptions.table.clone();
                table.row_count = body
                    .options
                    .get(crate::metadata::KUSTO_TOTAL_ROW_COUNT_OPTION)
                    .and_then(|n| n.parse().ok());
            }
            ObjectBody::View(body) => table.columns = body.columns.iter().map(col).collect(),
            ObjectBody::Routine(body) => {
                let params: Vec<String> = body
                    .params
                    .iter()
                    .map(|p| match &p.ty {
                        Some(t) => format!("{}:{}", p.name.spelling(), t.native),
                        None => p.name.spelling().to_string(),
                    })
                    .collect();
                table.parameters = Some(format!("({})", params.join(", ")));
            }
            _ => {}
        }
        tables.push(table);
    }
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    tables.dedup_by(|a, b| a.name == b.name);
    KqlSchema::new(database.unwrap_or_default(), tables)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::sqlmodel::{
        ColumnDef, Dialect, Fidelity, IncompleteRegions, ObjectFragment, ObjectRef, Provenance,
        SqlName, TableBody, TypeRef,
    };
    use std::collections::BTreeSet;

    fn name(s: &str) -> SqlName {
        SqlName::new(s, Dialect::SqlServer, false)
    }

    fn table(db: &str, t: &str, cols: &[(&str, &str)]) -> ObjectFragment {
        ObjectFragment {
            reference: ObjectRef::new(None, Some(name(db)), name(t)),
            kind: ObjectKind::Table,
            dialect: Dialect::SqlServer,
            body: ObjectBody::Table(TableBody {
                columns: cols
                    .iter()
                    .enumerate()
                    .map(|(i, (n, ty))| ColumnDef {
                        name: name(n),
                        ty: Some(TypeRef::parse(ty, Dialect::SqlServer)),
                        nullable: None,
                        default: None,
                        identity: false,
                        generated: None,
                        collation: None,
                        ordinal: i,
                    })
                    .collect(),
                ..TableBody::default()
            }),
            provenance: Provenance::Database {
                profile: "t".into(),
            },
            fidelity: Fidelity::Exact,
            references: Vec::new(),
        }
    }

    #[test]
    fn explorer_model_becomes_a_kql_schema_for_one_database() {
        let (snapshot, _) = ModelSnapshot::empty().apply(
            1,
            vec![
                table(
                    "Samples",
                    "StormEvents",
                    &[
                        ("StartTime", "datetime"),
                        ("State", "string"),
                        ("StormSummary", "dynamic"),
                    ],
                ),
                table("Other", "Logs", &[("Message", "string")]),
            ],
            &BTreeSet::new(),
            IncompleteRegions::default(),
        );
        let schema = schema_from_model(&snapshot, Some("Samples"));
        assert_eq!(schema.tables.len(), 1);
        let storm = schema.table("StormEvents").unwrap();
        assert_eq!(storm.column("StartTime").unwrap().ty, KqlType::DateTime);
        assert_eq!(storm.column("StormSummary").unwrap().ty, KqlType::Dynamic);
        assert_eq!(schema_from_model(&snapshot, None).tables.len(), 2);
    }

    /// A model with `AppLogs` (a datetime column) whose row count the
    /// data-model load did, or did not, read from the cluster.
    fn logs_model(row_count: Option<&str>) -> ModelSnapshot {
        let mut logs = table(
            "Samples",
            "AppLogs",
            &[("TimeGenerated", "datetime"), ("Level", "string")],
        );
        if let (Some(rows), ObjectBody::Table(body)) = (row_count, &mut logs.body) {
            body.options.insert(
                crate::metadata::KUSTO_TOTAL_ROW_COUNT_OPTION.to_string(),
                rows.to_string(),
            );
        }
        ModelSnapshot::empty()
            .apply(
                1,
                vec![logs],
                &BTreeSet::new(),
                IncompleteRegions::default(),
            )
            .0
    }

    #[test]
    fn table_row_count_from_the_cluster_reaches_the_kql_schema() {
        let schema = schema_from_model(&logs_model(Some("25000000")), Some("Samples"));
        assert_eq!(schema.table("AppLogs").unwrap().row_count, Some(25_000_000));
        let schema = schema_from_model(&logs_model(None), Some("Samples"));
        assert_eq!(schema.table("AppLogs").unwrap().row_count, None);
    }

    #[test]
    fn large_table_lint_fires_from_a_model_with_a_known_row_count() {
        let schema = schema_from_model(&logs_model(Some("25000000")), Some("Samples"));
        let d = super::super::diagnostics("AppLogs | summarize count() by Level", &schema);
        assert_eq!(d.iter().map(|d| d.code).collect::<Vec<_>>(), ["KQL004"]);
        assert!(d[0].evidence.contains("25,000,000"), "{}", d[0].evidence);
        assert!(
            d[0].evidence.contains("cluster's table details"),
            "{}",
            d[0].evidence
        );
        let filtered = super::super::diagnostics(
            "AppLogs | where TimeGenerated > ago(1h) | summarize count() by Level",
            &schema,
        );
        assert!(filtered.is_empty(), "{filtered:?}");
    }

    #[test]
    fn large_table_lint_stays_quiet_when_the_row_count_is_unknown_or_small() {
        for model in [
            logs_model(None),
            logs_model(Some("")),
            logs_model(Some("9999999")),
        ] {
            let schema = schema_from_model(&model, Some("Samples"));
            let d = super::super::diagnostics("AppLogs | summarize count() by Level", &schema);
            assert!(d.is_empty(), "{d:?}");
        }
    }
}
