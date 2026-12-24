//! The Oracle side of the explorer: which folders a schema gets, what lands
//! in them, and that every script a menu opens is Oracle SQL. The live test
//! runs the folders and scripts on a real server when `SQLLY_ORACLE_SERVER`
//! and `SQLLY_ORACLE_USER` are set (password in `SQLLY_ORACLE_PASSWORD`).

use super::*;
use crate::oracle_scripts::CompileTarget;
use crate::schema_tree::load::{
    database_extra_folders, fill_folder_from_snapshot, load_children_async, object_type_folders,
};
use crate::schema_tree::menus::{
    MenuAvailability, MenuEntry, action_to_event_for, menu_entries_for_context,
};
use sqlly_lang::sqlmodel as m;
use sqlly_lang::sqlmodel::DatabaseType;

fn availability(db: DatabaseType) -> MenuAvailability {
    MenuAvailability {
        is_connected: true,
        can_mutate: true,
        has_connection: true,
        db,
        ..Default::default()
    }
}

fn context(kind: NodeKind) -> ExplorerActionContext {
    let (schema, name) = match &kind {
        NodeKind::View { schema, name }
        | NodeKind::Procedure { schema, name }
        | NodeKind::Function { schema, name }
        | NodeKind::Trigger { schema, name, .. }
        | NodeKind::Synonym { schema, name, .. }
        | NodeKind::Sequence { schema, name }
        | NodeKind::Event { schema, name }
        | NodeKind::Package { schema, name }
        | NodeKind::ExternalTable { schema, name }
        | NodeKind::MaterializedView { schema, name } => (Some(schema.clone()), Some(name.clone())),
        _ => (None, None),
    };
    ExplorerActionContext {
        node_id: "test".into(),
        title: "test".into(),
        kind,
        server_id: None,
        database: Some("FREEPDB1".into()),
        schema,
        name,
        table: None,
        columns: Vec::new(),
        profile: None,
        copy_name: None,
        copy_qualified: None,
        position: gpui::Point::default(),
    }
}

fn actions(kind: NodeKind, db: DatabaseType) -> Vec<ExplorerMenuAction> {
    fn walk(entries: &[MenuEntry], out: &mut Vec<ExplorerMenuAction>) {
        for entry in entries {
            match entry {
                MenuEntry::Action { action, .. } | MenuEntry::ActionOwned { action, .. } => {
                    out.push(action.clone())
                }
                MenuEntry::SubmenuOwned { entries, .. } => walk(entries, out),
                MenuEntry::Separator => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(
        &menu_entries_for_context(&context(kind), &availability(db)),
        &mut out,
    );
    out
}

fn script(kind: NodeKind, action: ExplorerMenuAction) -> String {
    match action_to_event_for(DatabaseType::Oracle, &action, &context(kind)) {
        SchemaTreeEvent::OpenSqlInNewTab { sql, .. } => sql,
        _ => panic!("{action:?} should open a script"),
    }
}

fn package(name: &str) -> NodeKind {
    NodeKind::Package {
        schema: "HR".into(),
        name: name.into(),
    }
}

fn job(name: &str) -> NodeKind {
    NodeKind::Event {
        schema: "HR".into(),
        name: name.into(),
    }
}

#[test]
fn oracle_schemas_get_packages_jobs_external_tables_and_synonyms() {
    let folders = database_extra_folders("srv:x:db:D", 1, DatabaseType::Oracle);
    let title = |kind: fn(&NodeKind) -> bool| {
        folders
            .iter()
            .filter(|n| kind(&n.kind))
            .map(|n| n.title.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        title(|k| matches!(k, NodeKind::PackagesFolder)),
        ["Packages"]
    );
    assert_eq!(
        title(|k| matches!(k, NodeKind::EventsFolder)),
        ["Scheduler Jobs"]
    );
    assert_eq!(
        title(|k| matches!(k, NodeKind::ExternalTablesFolder)),
        ["External Tables"]
    );
    assert_eq!(
        title(|k| matches!(k, NodeKind::SynonymsFolder)),
        ["Synonyms"]
    );

    let mariadb = database_extra_folders("srv:x:db:D", 1, DatabaseType::MariaDb);
    assert!(mariadb.iter().any(|n| n.title == "Events"));
}

/// The data model holds a package as a routine so completion offers it; the
/// tree lists it in Packages only. Functions and procedures stay put, and
/// materialized views, which the model does not hold, load from the server.
#[test]
fn hydrated_oracle_folders_leave_packages_and_views_to_their_own_folders() {
    let d = m::Dialect::Oracle;
    let routine = |name: &str, kind, package: bool| m::ObjectFragment {
        reference: m::ObjectRef::new(
            None,
            Some(m::SqlName::new("HR", d, false)),
            m::SqlName::new(name, d, false),
        ),
        kind,
        dialect: d,
        body: m::ObjectBody::Routine(m::RoutineBody {
            language: package.then(|| sqlly_intel::metadata::PACKAGE_ROUTINE_LANGUAGE.to_string()),
            ..Default::default()
        }),
        provenance: m::Provenance::Database {
            profile: "p".into(),
        },
        fidelity: m::Fidelity::Exact,
        references: vec![],
    };
    let (snapshot, _) = m::ModelSnapshot::empty().apply(
        1,
        vec![
            routine("PAY", m::ObjectKind::Procedure, true),
            routine("RAISE", m::ObjectKind::Procedure, false),
            routine("TAX", m::ObjectKind::ScalarFunction, false),
        ],
        &std::collections::BTreeSet::new(),
        m::IncompleteRegions::default(),
    );
    let mut folders = object_type_folders("srv:x:db:D:sch:HR", 2);
    folders.extend(database_extra_folders(
        "srv:x:db:D:sch:HR",
        2,
        DatabaseType::Oracle,
    ));
    for folder in &mut folders {
        fill_folder_from_snapshot(folder, &snapshot, Some("HR"), DatabaseType::Oracle);
    }
    let folder = |kind: fn(&NodeKind) -> bool| folders.iter().find(|n| kind(&n.kind)).unwrap();
    let routines: Vec<String> = folder(|k| matches!(k, NodeKind::ProgrammabilityFolder))
        .children
        .iter()
        .skip(1)
        .map(|n| n.title.to_string())
        .collect();
    assert_eq!(routines, ["RAISE", "TAX"]);
    for lazy in [
        folder(|k| matches!(k, NodeKind::PackagesFolder)),
        folder(|k| matches!(k, NodeKind::MaterializedViewsFolder)),
    ] {
        assert!(matches!(lazy.load_state, LoadState::Unloaded));
    }
}

#[test]
fn oracle_menus_offer_compile_and_drop_what_oracle_refuses() {
    use ExplorerMenuAction as A;
    let compile = A::OracleCompile(CompileTarget::Object);
    let routine = |make: fn(String, String) -> NodeKind| make("HR".into(), "X".into());
    let view = routine(|schema, name| NodeKind::View { schema, name });
    let procedure = routine(|schema, name| NodeKind::Procedure { schema, name });
    let function = routine(|schema, name| NodeKind::Function { schema, name });
    let trigger = routine(|schema, name| NodeKind::Trigger {
        schema,
        table: None,
        name,
    });
    for kind in [&view, &procedure, &function, &trigger, &package("PAY")] {
        let oracle = actions(kind.clone(), DatabaseType::Oracle);
        assert_eq!(oracle.iter().filter(|a| **a == compile).count(), 1);
        assert!(!oracle.contains(&A::Rename), "{oracle:?}");
        let other = actions(kind.clone(), DatabaseType::MariaDb);
        assert!(!other.contains(&compile), "{other:?}");
    }
    assert!(
        actions(package("PAY"), DatabaseType::Oracle)
            .contains(&A::OracleCompile(CompileTarget::PackageBody))
    );
    let jobs = actions(job("NIGHTLY"), DatabaseType::Oracle);
    assert!(jobs.contains(&A::ScriptCreate) && jobs.contains(&A::ScriptDrop));
    assert!(!jobs.contains(&A::EditEvent) && !jobs.contains(&A::Properties));
    let folder = actions(NodeKind::EventsFolder, DatabaseType::Oracle);
    assert!(folder.contains(&A::Refresh) && !folder.contains(&A::Properties));
}

#[test]
fn oracle_menu_scripts_use_oracle_statements() {
    use ExplorerMenuAction as A;
    assert!(script(package("PAY"), A::ScriptDrop).ends_with("DROP PACKAGE \"HR\".\"PAY\";"));
    assert!(script(job("NIGHTLY"), A::ScriptDrop).contains("DBMS_SCHEDULER.DROP_JOB"));
    let external = NodeKind::ExternalTable {
        schema: "HR".into(),
        name: "FEED".into(),
    };
    assert!(script(external, A::ScriptDrop).ends_with("DROP TABLE \"HR\".\"FEED\";"));
    let view = NodeKind::MaterializedView {
        schema: "HR".into(),
        name: "MV".into(),
    };
    assert!(
        script(view, A::RefreshMaterializedView).contains("DBMS_MVIEW.REFRESH('\"HR\".\"MV\"');")
    );
    assert_eq!(
        script(package("PAY"), A::OracleCompile(CompileTarget::PackageBody)),
        "ALTER PACKAGE \"HR\".\"PAY\" COMPILE BODY;"
    );
}

#[cfg(not(target_arch = "wasm32"))]
mod live {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};
    use sqlly_engines::oracle::{execute_batch_on_client, open_client};

    const SETUP: &[&str] = &[
        "CREATE PACKAGE xpl_pkg AS\n  PROCEDURE ping(p NUMBER);\nEND xpl_pkg;",
        "CREATE PACKAGE BODY xpl_pkg AS\n  PROCEDURE ping(p NUMBER) IS\n  BEGIN\n    NULL;\n  END;\nEND xpl_pkg;",
        "CREATE PACKAGE xpl_spec_only AS c CONSTANT NUMBER := 1; END;",
        "CREATE PROCEDURE \"xpl Proc\" AS BEGIN NULL; END;",
        "CREATE FUNCTION xpl_fn RETURN NUMBER AS BEGIN RETURN 1; END;",
        "CREATE TABLE xpl_t (id NUMBER PRIMARY KEY)",
        "CREATE TRIGGER xpl_trg BEFORE INSERT ON xpl_t FOR EACH ROW\nBEGIN\n  NULL;\nEND;",
        "CREATE VIEW xpl_v AS SELECT * FROM xpl_t",
        "CREATE SYNONYM xpl_syn FOR xpl_t",
        "CREATE SEQUENCE xpl_seq",
        "CREATE MATERIALIZED VIEW xpl_mv AS SELECT id FROM xpl_t",
        "BEGIN DBMS_SCHEDULER.CREATE_JOB(job_name => 'XPL_JOB', job_type => 'PLSQL_BLOCK', job_action => 'begin null; end;', repeat_interval => 'FREQ=DAILY;BYHOUR=3', enabled => FALSE, comments => 'it''s a test'); END;",
        "BEGIN DBMS_SCHEDULER.CREATE_JOB(job_name => '\"xpl Job\"', job_type => 'STORED_PROCEDURE', job_action => 'XPL_PKG.PING', number_of_arguments => 1, enabled => FALSE); DBMS_SCHEDULER.SET_JOB_ARGUMENT_VALUE('\"xpl Job\"', 1, '5'); END;",
    ];

    fn profile() -> Option<ConnectionProfile> {
        let mut p = ConnectionProfile::sql_login(
            "oracle-explorer",
            std::env::var("SQLLY_ORACLE_SERVER").ok()?,
            std::env::var("SQLLY_ORACLE_USER").ok()?,
            SecretRef {
                provider: SecretProvider::Environment,
                key: "SQLLY_ORACLE_PASSWORD".into(),
            },
        );
        p.port = std::env::var("SQLLY_ORACLE_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1521);
        p.database =
            Some(std::env::var("SQLLY_ORACLE_SERVICE").unwrap_or_else(|_| "FREEPDB1".into()));
        p.database_type = DatabaseType::Oracle;
        p.encrypt = false;
        Some(p)
    }

    /// Needs a login that owns nothing named `XPL_*`; `SQLLY_ORACLE_DIRECTORY`
    /// names a directory it may read, for the external table.
    #[tokio::test]
    async fn explorer_folders_and_scripts_work_on_a_live_server() {
        let Some(profile) = profile() else {
            eprintln!("skipping: SQLLY_ORACLE_SERVER/USER not set");
            return;
        };
        let client = open_client(&profile).await.expect("connect");
        for sql in SETUP {
            execute_batch_on_client(&client, sql)
                .await
                .unwrap_or_else(|e| panic!("{sql}\n{e}"));
        }
        let directory = std::env::var("SQLLY_ORACLE_DIRECTORY").ok();
        if let Some(directory) = &directory {
            execute_batch_on_client(&client, &format!("CREATE TABLE xpl_ext (a NUMBER, b VARCHAR2(20)) ORGANIZATION EXTERNAL (TYPE ORACLE_LOADER DEFAULT DIRECTORY {directory} ACCESS PARAMETERS (RECORDS DELIMITED BY NEWLINE FIELDS TERMINATED BY ',') LOCATION ('xpl.csv')) REJECT LIMIT UNLIMITED"))
                .await
                .expect("external table");
        }
        let services = Services::new();
        let owner = std::env::var("SQLLY_ORACLE_USER")
            .unwrap()
            .to_ascii_uppercase();
        let base = format!("srv:x:db:FREEPDB1:sch:{owner}");
        let list = async |kind: NodeKind| -> Vec<TreeNode> {
            load_children_async(
                &services,
                &profile,
                &kind,
                &format!("{base}:folder"),
                0,
                crate::preferences::DataModelPreferences::default(),
                &ForeignKeyCache::default(),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("{kind:?}: {e}"))
        };
        let titles = |nodes: &[TreeNode]| -> Vec<String> {
            nodes
                .iter()
                .map(|n| n.title.to_string())
                .filter(|t| t.to_ascii_uppercase().starts_with("XPL"))
                .collect()
        };
        let packages = list(NodeKind::PackagesFolder).await;
        let jobs = list(NodeKind::EventsFolder).await;
        let external = list(NodeKind::ExternalTablesFolder).await;
        let synonyms = list(NodeKind::SynonymsFolder).await;
        assert_eq!(titles(&packages), ["XPL_PKG", "XPL_SPEC_ONLY"]);
        assert_eq!(titles(&jobs), ["xpl Job", "XPL_JOB"]);
        assert_eq!(titles(&synonyms), ["XPL_SYN"]);
        assert_eq!(
            titles(&external),
            directory.iter().map(|_| "XPL_EXT").collect::<Vec<_>>()
        );
        let routines = list(NodeKind::ProgrammabilityFolder).await;
        assert_eq!(titles(&routines), ["xpl Proc", "XPL_FN"]);
        assert_eq!(titles(&list(NodeKind::TablesFolder).await), ["XPL_T"]);

        let named = |make: fn(String, String) -> NodeKind, name: &str| {
            make(owner.clone(), name.to_string())
        };
        let mut leaves: Vec<NodeKind> = packages
            .iter()
            .chain(&jobs)
            .chain(&external)
            .chain(&synonyms)
            .map(|n| n.kind.clone())
            .collect();
        leaves.push(named(
            |schema, name| NodeKind::Sequence { schema, name },
            "XPL_SEQ",
        ));
        leaves.push(named(
            |schema, name| NodeKind::MaterializedView { schema, name },
            "XPL_MV",
        ));
        leaves.push(named(
            |schema, name| NodeKind::Trigger {
                schema,
                table: None,
                name,
            },
            "XPL_TRG",
        ));

        // Compile everything that compiles, then drop and recreate each leaf
        // from the scripts the menu opens.
        let run = async |sql: &str| {
            execute_batch_on_client(&client, sql)
                .await
                .unwrap_or_else(|e| panic!("Oracle refused:\n{sql}\n{e}"));
        };
        for kind in [
            packages[0].kind.clone(),
            named(
                |schema, name| NodeKind::Procedure { schema, name },
                "xpl Proc",
            ),
            named(|schema, name| NodeKind::Function { schema, name }, "XPL_FN"),
            named(|schema, name| NodeKind::View { schema, name }, "XPL_V"),
            leaves.last().unwrap().clone(),
        ] {
            run(&script(
                kind,
                ExplorerMenuAction::OracleCompile(CompileTarget::Object),
            ))
            .await;
        }
        run(&script(
            packages[0].kind.clone(),
            ExplorerMenuAction::OracleCompile(CompileTarget::PackageBody),
        ))
        .await;
        run(&script(
            named(
                |schema, name| NodeKind::MaterializedView { schema, name },
                "XPL_MV",
            ),
            ExplorerMenuAction::RefreshMaterializedView,
        ))
        .await;
        for kind in &leaves {
            let create =
                crate::oracle_scripts::fetch_create_script(&services, &profile, "FREEPDB1", kind)
                    .await
                    .unwrap_or_else(|| panic!("no script for {kind:?}"));
            println!("---- {kind:?}\n{create}");
            let drop = script(kind.clone(), ExplorerMenuAction::ScriptDrop);
            run(&drop).await;
            run(&create).await;
        }
        assert_eq!(
            titles(&list(NodeKind::PackagesFolder).await),
            titles(&packages)
        );
        assert_eq!(titles(&list(NodeKind::EventsFolder).await), titles(&jobs));
        assert_eq!(
            titles(&list(NodeKind::ExternalTablesFolder).await),
            titles(&external)
        );
        assert_eq!(
            titles(&list(NodeKind::SynonymsFolder).await),
            titles(&synonyms)
        );
    }
}
