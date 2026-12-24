//! Oracle forms of the explorer's object scripts: the statements whose
//! wording differs from every other engine (scheduler jobs, external tables,
//! materialized view refresh, `COMPILE`), and the finishing `DBMS_METADATA`
//! output needs before it runs as a script. Everything here opens for review;
//! nothing executes.

use crate::table_actions::{QualifiedTable, ScriptObjectKind};
use sqlly_core::DatabaseType;

/// What an `ALTER … COMPILE` script recompiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompileTarget {
    /// The object itself; for a package, its specification and body.
    Object,
    /// A package's body alone.
    PackageBody,
}

/// Object kinds with an Oracle `ALTER … COMPILE` form in the explorer.
pub fn can_compile(kind: ScriptObjectKind) -> bool {
    use ScriptObjectKind as K;
    matches!(
        kind,
        K::Package | K::Procedure | K::Function | K::Trigger | K::View
    )
}

fn quoted(object: &QualifiedTable) -> String {
    object.schema_qualified_table_for(DatabaseType::Oracle)
}

/// `"schema"."name"` as the string argument DBMS_* procedures take.
fn name_argument(object: &QualifiedTable) -> String {
    format!("'{}'", always_quoted(object).replace('\'', "''"))
}

fn always_quoted(object: &QualifiedTable) -> String {
    let name = format!("\"{}\"", object.table);
    match object.schema.as_deref().filter(|s| !s.is_empty()) {
        Some(schema) => format!("\"{schema}\".{name}"),
        None => name,
    }
}

/// `ALTER … COMPILE` for review. Running it reports the unit's compiler
/// errors in Messages, like any `CREATE OR REPLACE`.
pub fn compile_sql(
    kind: ScriptObjectKind,
    object: &QualifiedTable,
    target: CompileTarget,
) -> String {
    let body = match target {
        CompileTarget::PackageBody => " BODY",
        CompileTarget::Object => "",
    };
    let mut sql = format!(
        "ALTER {} {} COMPILE{body};",
        kind.sql_keyword(),
        quoted(object)
    );
    // Compiling a package compiles its body too, but the automatic report
    // covers only the unit the statement names.
    if kind == ScriptObjectKind::Package && target == CompileTarget::Object {
        sql.push_str(&format!("\nSHOW ERRORS PACKAGE BODY {}", quoted(object)));
    }
    sql
}

/// The drop script for the kinds whose generic `DROP <kind>` Oracle does not
/// accept; `None` for the rest.
pub fn drop_sql(kind: ScriptObjectKind, object: &QualifiedTable) -> Option<String> {
    match kind {
        ScriptObjectKind::Event => Some(format!(
            "BEGIN\n  -- Review carefully: this permanently drops scheduler job {}.\n  DBMS_SCHEDULER.DROP_JOB(job_name => {});\nEND;\n/",
            quoted(object),
            name_argument(object)
        )),
        ScriptObjectKind::ExternalTable => Some(format!(
            "-- Review carefully: this permanently drops external table {0}. Its data files stay where they are.\nDROP TABLE {0};",
            quoted(object)
        )),
        _ => None,
    }
}

pub fn refresh_materialized_view_sql(object: &QualifiedTable) -> String {
    format!(
        "BEGIN\n  -- Review, then run.\n  DBMS_MVIEW.REFRESH({});\nEND;\n/",
        name_argument(object)
    )
}

/// Turn a `DBMS_METADATA.GET_DDL` result into a script that runs as is:
/// PL/SQL units lose the redundant `EDITIONABLE` and end with `/`, a trigger's trailing `ALTER TRIGGER … ENABLE`
/// becomes its own statement, plain DDL ends with `;`, and a scheduler job
/// (scripted without its owner) is created in the schema it came from.
pub fn create_script(kind: ScriptObjectKind, object: &QualifiedTable, ddl: &str) -> String {
    // EDITIONABLE is the default and only gets in the way of recognising the
    // unit as PL/SQL; NONEDITIONABLE is kept.
    let ddl = ddl
        .trim()
        .lines()
        .map(|line| {
            match line
                .trim_start()
                .strip_prefix("CREATE OR REPLACE EDITIONABLE ")
            {
                Some(rest) => format!("CREATE OR REPLACE {rest}"),
                None => line.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    match kind {
        ScriptObjectKind::Package | ScriptObjectKind::Procedure | ScriptObjectKind::Function => {
            format!("{ddl}\n/")
        }
        ScriptObjectKind::Trigger => {
            let alter = format!("\nALTER TRIGGER {} ", always_quoted(object));
            match ddl.rfind(&alter) {
                Some(at) => format!(
                    "{}\n/\n\n{};",
                    ddl[..at].trim_end(),
                    ddl[at..].trim().trim_end_matches(';')
                ),
                None => format!("{ddl}\n/"),
            }
        }
        ScriptObjectKind::Event => {
            let bare = format!("('\"{}\"'", object.table.replace('\'', "''"));
            let qualified = format!("({}", name_argument(object));
            format!("{}\n/", ddl.replace(&bare, &qualified))
        }
        _ if ddl.ends_with(';') => ddl,
        _ => format!("{ddl};"),
    }
}

/// The CREATE script of an Oracle leaf object (package, job, external table,
/// synonym, sequence, trigger, materialized view), from `DBMS_METADATA`.
pub(crate) async fn fetch_create_script(
    services: &sqlly_services::Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    kind: &crate::schema_tree::NodeKind,
) -> Option<String> {
    use crate::schema_tree::NodeKind;
    use sqlly_intel::metadata::MetadataQuery;

    let script_kind = crate::schema_tree::script_object_kind_public(kind)?;
    let (schema, name) = match kind {
        NodeKind::Trigger { schema, name, .. }
        | NodeKind::Sequence { schema, name }
        | NodeKind::Synonym { schema, name, .. }
        | NodeKind::MaterializedView { schema, name }
        | NodeKind::ExternalTable { schema, name }
        | NodeKind::Package { schema, name }
        | NodeKind::Event { schema, name } => (schema.clone(), name.clone()),
        _ => return None,
    };
    let object = QualifiedTable::new(&name).with_schema(&schema);
    let query = match kind {
        NodeKind::Trigger { .. } => MetadataQuery::TriggerDefinition { schema, name },
        NodeKind::Package { .. } => MetadataQuery::PackageDefinition { schema, name },
        _ => MetadataQuery::ObjectDefinition {
            schema,
            object: name,
        },
    };
    match services
        .metadata
        .object_definition_text(profile, database, &query)
        .await
    {
        Ok(ddl) => ddl.map(|ddl| create_script(script_kind, &object, &ddl)),
        Err(error) => {
            tracing::warn!("Oracle definition could not be read: {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ScriptObjectKind as K;

    fn object(name: &str) -> QualifiedTable {
        QualifiedTable::new(name).with_schema("HR")
    }

    #[test]
    fn compile_scripts_name_the_unit() {
        let sql = |kind, target| compile_sql(kind, &object("PAY"), target);
        assert_eq!(
            sql(K::Package, CompileTarget::Object),
            "ALTER PACKAGE \"HR\".\"PAY\" COMPILE;\nSHOW ERRORS PACKAGE BODY \"HR\".\"PAY\""
        );
        assert_eq!(
            sql(K::Package, CompileTarget::PackageBody),
            "ALTER PACKAGE \"HR\".\"PAY\" COMPILE BODY;"
        );
        for (kind, word) in [
            (K::Procedure, "PROCEDURE"),
            (K::Function, "FUNCTION"),
            (K::Trigger, "TRIGGER"),
            (K::View, "VIEW"),
        ] {
            assert!(can_compile(kind));
            assert_eq!(
                sql(kind, CompileTarget::Object),
                format!("ALTER {word} \"HR\".\"PAY\" COMPILE;")
            );
        }
        assert!(!can_compile(K::Table));
    }

    #[test]
    fn jobs_and_external_tables_drop_with_oracle_statements() {
        let job = drop_sql(K::Event, &object("it's nightly")).unwrap();
        assert!(
            job.contains("DBMS_SCHEDULER.DROP_JOB(job_name => '\"HR\".\"it''s nightly\"');"),
            "{job}"
        );
        assert!(
            job.ends_with("END;\n/") && !job.contains("DROP EVENT"),
            "{job}"
        );
        let external = drop_sql(K::ExternalTable, &object("FEED")).unwrap();
        assert!(
            external.ends_with("DROP TABLE \"HR\".\"FEED\";"),
            "{external}"
        );
        assert!(drop_sql(K::Package, &object("PAY")).is_none());
    }

    #[test]
    fn metadata_output_becomes_a_runnable_script() {
        let trigger = create_script(
            K::Trigger,
            &object("TRG"),
            "\n  CREATE OR REPLACE EDITIONABLE TRIGGER \"HR\".\"TRG\" before insert on t for each row begin null; end;\nALTER TRIGGER \"HR\".\"TRG\" ENABLE\n",
        );
        assert!(
            trigger.starts_with("CREATE OR REPLACE TRIGGER"),
            "{trigger}"
        );
        assert!(
            trigger.ends_with("end;\n/\n\nALTER TRIGGER \"HR\".\"TRG\" ENABLE;"),
            "{trigger}"
        );
        let job = create_script(
            K::Event,
            &object("JOB"),
            "\nBEGIN\ndbms_scheduler.create_job('\"JOB\"',\njob_type=>'PLSQL_BLOCK');\nsys.dbms_scheduler.set_attribute('\"JOB\"','NLS_ENV','x');\nCOMMIT;\nEND;\n",
        );
        assert_eq!(job.matches("('\"HR\".\"JOB\"'").count(), 2, "{job}");
        assert!(
            job.starts_with("BEGIN") && job.ends_with("END;\n/"),
            "{job}"
        );
        let synonym = create_script(K::Synonym, &object("S"), "\n CREATE SYNONYM S FOR T\n");
        assert_eq!(synonym, "CREATE SYNONYM S FOR T;");
        let package = create_script(K::Package, &object("P"), "CREATE PACKAGE p AS END;");
        assert_eq!(package, "CREATE PACKAGE p AS END;\n/");
    }
}
