//! The Studio's seam to the pure Studio core in `sqlly_intel::graph::studio`.
//!
//! The window reaches the capability probe, the native and relational
//! schema loaders, the search parser, export and saved projects only
//! through the functions here. Each one runs the core's catalog SQL (every
//! statement through the read-only gate) and hands the rows back to the
//! core's pure parser, or converts the app's types into the core's.

use std::collections::BTreeMap;

use sqlly_core::ConnectionProfile;
use sqlly_intel::graph::catalog::{CatalogQuery, CatalogResult};
use sqlly_intel::graph::registry::graph_engine;
use sqlly_intel::graph::studio::export::{Export, FieldPolicy, SvgOptions};
use sqlly_intel::graph::studio::ir::SearchSpec;
use sqlly_intel::graph::studio::native::{
    from_property_graph, parse_sqlserver_schema, sqlserver_catalog_queries,
};
use sqlly_intel::graph::studio::persist::{
    Camera as SavedCamera, CaptureOptions, ConnectionRef, PersistError, Recovery, SavedScene,
    StudioProject, reopen_check,
};
use sqlly_intel::graph::studio::perspective::Perspective;
use sqlly_intel::graph::studio::probe::{probe_queries, target_from_probe};
use sqlly_intel::graph::studio::relational::{
    ColumnInput, ForeignKeyInput, PrimaryKeyInput, RelationalInput, TableInput, build_schema,
};
use sqlly_intel::graph::studio::scene::Scene;
use sqlly_intel::graph::studio::schema::{NodeSource, NodeTypeDef, SchemaWarning, StudioSchema};
use sqlly_intel::graph::studio::search::{RecentValues, parse_search as core_parse, suggest};
use sqlly_intel::graph::studio::target::StudioTarget;
use sqlly_intel::graph::target::GraphTarget;
use sqlly_lang::graph::GraphDialect;
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::metadata::PrimaryKeyRow;
use sqlly_services::{BulkColumnRow, ForeignKeyRow, Services};

pub use sqlly_intel::graph::studio::export::ExportScope;

use crate::tool_dialog::ToolQuerySet;

/// Rows a catalog query may return.
const CATALOG_ROW_CAP: usize = 50_000;

// ---------------------------------------------------------------------------
// Catalog queries
// ---------------------------------------------------------------------------

/// Run catalog queries in order, each through the read-only gate; the
/// first refusal or database error stops the run.
async fn run_catalog(
    services: &Services,
    profile: &ConnectionProfile,
    queries: &[CatalogQuery],
) -> Result<Vec<(String, ToolQuerySet)>, String> {
    let mut out = Vec::new();
    for q in queries {
        super::model::gate_statement(profile.database_type, &q.text, false)?;
        let result = crate::tool_dialog::execute_collect_with_cap(
            services,
            profile,
            &q.text,
            CATALOG_ROW_CAP,
        )
        .await;
        if let Some(e) = result.error {
            return Err(e);
        }
        out.push((
            q.id.clone(),
            result.sets.into_iter().next().unwrap_or_default(),
        ));
    }
    Ok(out)
}

fn as_results(sets: &[(String, ToolQuerySet)]) -> Vec<CatalogResult<'_>> {
    sets.iter()
        .map(|(id, s)| CatalogResult {
            id,
            columns: &s.columns,
            rows: &s.rows,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Capability probe
// ---------------------------------------------------------------------------

/// What the probe found out about the server.
#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub target: StudioTarget,
    /// The probe could not finish; the target is the conservative one
    /// (no native graph).
    pub error: Option<String>,
}

/// Probe the server's version, extensions/modules and graph catalogs.
pub async fn probe(services: &Services, profile: &ConnectionProfile) -> ProbeOutcome {
    let db = profile.database_type;
    match run_catalog(services, profile, &probe_queries(db)).await {
        Ok(sets) => ProbeOutcome {
            target: target_from_probe(db, &as_results(&sets)),
            error: None,
        },
        Err(e) => ProbeOutcome {
            target: target_from_probe(db, &[]),
            error: Some(e),
        },
    }
}

// ---------------------------------------------------------------------------
// Schema loading
// ---------------------------------------------------------------------------

/// Load the native graph schema the probe found: SQL Server node/edge
/// tables through their own catalog, SQL/PGQ, AGE and FalkorDB through the
/// shared property-graph catalog (the first graph of each dialect).
/// `Ok(None)` means there is no native graph in this database.
pub async fn load_native_schema(
    services: &Services,
    profile: &ConnectionProfile,
    target: &StudioTarget,
) -> Result<Option<StudioSchema>, String> {
    let mut out: Option<StudioSchema> = None;
    let mut errors = Vec::new();
    for dialect in &target.caps.native {
        let loaded = if *dialect == GraphDialect::SqlServer {
            let queries = sqlserver_catalog_queries(&target.caps);
            match run_catalog(services, profile, &queries).await {
                Ok(sets) => parse_sqlserver_schema(&as_results(&sets))
                    .map(|s| (!s.node_types.is_empty() || !s.edge_types.is_empty()).then_some(s))
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e),
            }
        } else {
            let engine = graph_engine(GraphTarget::Native(*dialect));
            match run_catalog(services, profile, &engine.list_graphs_queries()).await {
                Ok(sets) => match engine.parse_graphs(&as_results(&sets)) {
                    Ok(graphs) => match graphs.into_iter().next() {
                        Some(mut graph) => {
                            // Schemaless labels: sample property names; a
                            // failure keeps the labels without properties.
                            let samples = engine.sample_properties_queries(&graph);
                            if !samples.is_empty()
                                && let Ok(sets) = run_catalog(services, profile, &samples).await
                            {
                                let _ =
                                    engine.apply_property_samples(&mut graph, &as_results(&sets));
                            }
                            Ok(Some(from_property_graph(&graph)))
                        }
                        None => Ok(None),
                    },
                    Err(e) => Err(e.to_string()),
                },
                Err(e) => Err(e),
            }
        };
        match loaded {
            Ok(Some(schema)) => match &mut out {
                Some(existing) => existing.merge(schema),
                None => out = Some(schema),
            },
            Ok(None) => {}
            Err(e) => errors.push(e),
        }
    }
    match out {
        Some(mut schema) => {
            for detail in errors {
                schema.partial = true;
                schema
                    .warnings
                    .push(SchemaWarning::PartialMetadata { detail });
            }
            Ok(Some(schema))
        }
        None if !errors.is_empty() => Err(errors.join("\n")),
        None => Ok(None),
    }
}

/// Load the relational (FK-derived) schema from the metadata service.
pub async fn load_relational_schema(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
) -> Result<StudioSchema, String> {
    let db = profile.database_type;
    if db.is_command_engine() || db.is_document_store() {
        return Ok(StudioSchema::default());
    }
    let tables = services
        .metadata
        .list_tables(profile, database, None)
        .await
        .map_err(|e| e.to_string())?;
    let mut table_rows: Vec<(String, String, bool)> = tables
        .into_iter()
        .map(|n| (n.schema.unwrap_or_default(), n.name, false))
        .collect();
    // Keys, FKs, columns and views are best-effort: a permission failure
    // there shows as partial metadata (G04), never as an escalation.
    if let Ok(views) = services.metadata.list_views(profile, database, None).await {
        table_rows.extend(
            views
                .into_iter()
                .map(|n| (n.schema.unwrap_or_default(), n.name, true)),
        );
    }
    let fks = services.metadata.list_foreign_keys(profile, database).await;
    let pks = services.metadata.list_primary_keys(profile, database).await;
    let columns = services.metadata.list_all_columns(profile, database).await;
    let partial = fks.is_err() || pks.is_err() || columns.is_err();
    let mut input = relational_input(
        db,
        &table_rows,
        &fks.unwrap_or_default(),
        &pks.unwrap_or_default(),
        &columns.unwrap_or_default(),
    );
    input.partial = partial;
    Ok(build_schema(&input))
}

/// The metadata service's rows as the relational builder's input.
pub fn relational_input(
    db: DatabaseType,
    tables: &[(String, String, bool)],
    fks: &[ForeignKeyRow],
    pks: &[PrimaryKeyRow],
    columns: &[BulkColumnRow],
) -> RelationalInput {
    // Apache AGE keeps its catalog in `ag_catalog` and each graph as a
    // schema of label tables next to `_ag_label_vertex`: storage, not data
    // to explore.
    let age_graphs: std::collections::HashSet<&str> = tables
        .iter()
        .filter(|(_, name, _)| name == "_ag_label_vertex")
        .map(|(schema, _, _)| schema.as_str())
        .collect();
    let skip = |schema: &str, _table: &str| {
        schema.eq_ignore_ascii_case("ag_catalog") || age_graphs.contains(schema)
    };
    let mut input = RelationalInput::new(db.family());
    input.tables = tables
        .iter()
        .filter(|(schema, name, _)| !skip(schema, name))
        .map(|(schema, name, is_view)| TableInput {
            schema: schema.clone(),
            name: name.clone(),
            is_view: *is_view,
            estimated_rows: None,
        })
        .collect();
    input.columns = columns
        .iter()
        .filter(|c| !skip(&c.schema, &c.object))
        .map(|c| ColumnInput {
            schema: c.schema.clone(),
            table: c.object.clone(),
            column: c.column.clone(),
            type_name: c.type_name.clone(),
            nullable: c.nullable,
            is_identity: c.is_identity,
        })
        .collect();
    input.primary_keys = pks
        .iter()
        .filter(|p| !skip(&p.schema, &p.table))
        .map(|p| PrimaryKeyInput {
            schema: p.schema.clone(),
            table: p.table.clone(),
            column: p.column.clone(),
            key_ordinal: p.key_ordinal,
        })
        .collect();
    input.foreign_keys = fks
        .iter()
        .filter(|f| !skip(&f.from_schema, &f.from_table) && !skip(&f.to_schema, &f.to_table))
        .map(|f| ForeignKeyInput {
            constraint_name: f.constraint_name.clone(),
            from_schema: f.from_schema.clone(),
            from_table: f.from_table.clone(),
            from_column: f.from_column.clone(),
            to_schema: f.to_schema.clone(),
            to_table: f.to_table.clone(),
            to_column: f.to_column.clone(),
            ordinal: None,
        })
        .collect();
    input
}

/// `SELECT COUNT(*)` over one node type's table, identifiers quoted from
/// the schema (G16). `None` for types that are not a plain table.
pub fn type_count_sql(db: DatabaseType, node_type: &NodeTypeDef) -> Option<String> {
    let table = match &node_type.source {
        NodeSource::Table { table }
        | NodeSource::SqlServerNode { table }
        | NodeSource::PgqVertex { table, .. } => table,
        _ => return None,
    };
    if db.is_command_engine() || db.is_document_store() {
        return None;
    }
    let name = match &table.schema {
        Some(s) if !s.is_empty() => {
            format!(
                "{}.{}",
                db.quote_identifier(s),
                db.quote_identifier(&table.name)
            )
        }
        _ => db.quote_identifier(&table.name),
    };
    Some(format!("SELECT COUNT(*) AS row_count FROM {name}"))
}

// ---------------------------------------------------------------------------
// Search bar
// ---------------------------------------------------------------------------

/// A parsed search: the IR plus whether it scans the table (the UI warns).
pub struct Search {
    pub spec: SearchSpec,
    pub broad_scan: bool,
}

/// Parse the search text against the schema. The error is the parser's
/// own message pointing at the offending token.
pub fn parse_search(text: &str, schema: &StudioSchema) -> Result<Search, String> {
    core_parse(schema, text)
        .map(|p| Search {
            broad_scan: p.broad_scan(),
            spec: p.spec,
        })
        .map_err(|e| e.message)
}

/// One autocomplete entry: what the popup shows and the full search text
/// accepting it produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub label: String,
    pub detail: String,
    pub replacement: String,
}

/// Completions for the end of the search text.
pub fn search_suggestions(text: &str, schema: &StudioSchema, limit: usize) -> Vec<Suggestion> {
    suggest(schema, text, text.len(), &RecentValues::default())
        .into_iter()
        .take(limit)
        .map(|s| {
            let start = s.replace.start.min(text.len());
            let end = s.replace.end.clamp(start, text.len());
            Suggestion {
                replacement: format!("{}{}{}", &text[..start], s.insert, &text[end..]),
                label: s.label,
                detail: s.detail.unwrap_or_default(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Svg,
    NodesCsv,
    EdgesCsv,
    Json,
    GraphMl,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Svg => "svg",
            ExportFormat::NodesCsv | ExportFormat::EdgesCsv => "csv",
            ExportFormat::Json => "json",
            ExportFormat::GraphMl => "graphml",
        }
    }

    pub fn file_stem(self) -> &'static str {
        match self {
            ExportFormat::NodesCsv => "graph-nodes",
            ExportFormat::EdgesCsv => "graph-edges",
            _ => "graph",
        }
    }
}

/// Render the scene in `format` under the default field policy (wide and
/// sensitive values left out, G24). Node positions come from the scene, so
/// the caller stores the live positions first.
pub fn export_scene(
    scene: &Scene,
    schema: &StudioSchema,
    perspective: &Perspective,
    format: ExportFormat,
    scope: ExportScope,
    svg: &SvgOptions,
) -> String {
    let policy = FieldPolicy::default();
    let export = Export::new(scene, scope, &policy)
        .with_schema(schema)
        .with_perspective(perspective);
    match format {
        ExportFormat::Svg => export.svg(svg),
        ExportFormat::NodesCsv => export.nodes_csv(),
        ExportFormat::EdgesCsv => export.edges_csv(),
        ExportFormat::Json => export.json(),
        ExportFormat::GraphMl => export.graphml(),
    }
}

// ---------------------------------------------------------------------------
// Saved projects
// ---------------------------------------------------------------------------

/// A project file holding this scene: identities, positions, pins, hidden
/// state and the camera; no property values and no credentials (§11).
pub fn save_project(scene: &Scene, profile: &ConnectionProfile, camera: (f32, f32, f32)) -> String {
    let connection = ConnectionRef {
        profile_id: scene.scope.connection.clone(),
        display_name: profile.name.clone(),
        database: scene.scope.database.clone(),
    };
    let mut project = StudioProject::new(scene.scope.database.clone(), connection);
    project.scenes.push(SavedScene::capture(
        scene,
        CaptureOptions {
            name: scene.scope.database.clone(),
            camera: SavedCamera {
                x: camera.0,
                y: camera.1,
                zoom: camera.2,
            },
            ..CaptureOptions::default()
        },
    ));
    project.to_json()
}

/// What opening a project did.
pub enum Opened {
    /// Restored: nodes added, records lost to schema drift, and the camera.
    Restored {
        nodes: usize,
        lost: usize,
        camera: (f32, f32, f32),
    },
    /// Saved for another database (identities are only valid there).
    OtherDatabase(String),
    Failed(String),
}

/// Read a project file and restore its first scene onto `scene`, after
/// checking it against the current schema (G23).
pub fn open_project(text: &str, scene: &mut Scene, schema: &StudioSchema) -> Opened {
    let project = match StudioProject::from_json(text) {
        Ok((p, _)) => p,
        Err(e) => return Opened::Failed(e.to_string()),
    };
    let Some(saved) = project.scenes.first() else {
        return Opened::Failed(String::new());
    };
    let drift = reopen_check(&project, schema, &scene.scope);
    match saved.restore(scene) {
        Ok(report) => Opened::Restored {
            nodes: report.nodes,
            lost: drift
                .items
                .iter()
                .filter(|i| i.recovery == Recovery::Lost)
                .map(|i| i.records)
                .sum(),
            camera: (saved.camera.x, saved.camera.y, saved.camera.zoom),
        },
        Err(PersistError::ScopeMismatch { saved_database, .. }) => {
            Opened::OtherDatabase(saved_database)
        }
        Err(e) => Opened::Failed(e.to_string()),
    }
}

/// Live positions as the scene's stored positions (before export/save).
pub fn store_positions(scene: &mut Scene, positions: &BTreeMap<String, (f32, f32)>) {
    let at: Vec<(String, (f32, f32))> = positions.iter().map(|(k, p)| (k.clone(), *p)).collect();
    scene.set_positions(&at, false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_intel::graph::studio::identity::{KeyValue, NodeIdentity, SourceScope};
    use sqlly_intel::graph::studio::scene::{DeltaNode, ExpansionKind, GraphDelta};
    use sqlly_intel::graph::studio::schema::TypeId;
    use sqlly_lang::graph::TableRef;

    fn fk(c: &str, ft: &str, fc: &str, tt: &str, tc: &str) -> ForeignKeyRow {
        ForeignKeyRow {
            constraint_name: c.into(),
            from_schema: "dbo".into(),
            from_table: ft.into(),
            from_column: fc.into(),
            to_schema: "dbo".into(),
            to_table: tt.into(),
            to_column: tc.into(),
        }
    }

    fn col(t: &str, c: &str, ty: &str, nullable: bool) -> BulkColumnRow {
        BulkColumnRow {
            schema: "dbo".into(),
            object: t.into(),
            column: c.into(),
            type_name: Some(ty.into()),
            nullable: Some(nullable),
            is_identity: false,
        }
    }

    pub(super) fn sample() -> StudioSchema {
        let tables = vec![
            ("dbo".to_string(), "Customer".to_string(), false),
            ("dbo".to_string(), "Order".to_string(), false),
        ];
        let fks = vec![
            fk("FK_Order_Customer", "Order", "CustomerId", "Customer", "Id"),
            fk("FK_Order_ShipTo", "Order", "ShipToId", "Customer", "Id"),
        ];
        let pk = |t: &str| PrimaryKeyRow {
            schema: "dbo".into(),
            table: t.into(),
            column: "Id".into(),
            key_ordinal: 1,
        };
        let pks = vec![pk("Customer"), pk("Order")];
        let cols = vec![
            col("Customer", "Id", "int", false),
            col("Customer", "Name", "nvarchar(100)", false),
            col("Order", "Id", "int", false),
            col("Order", "CustomerId", "int", false),
            col("Order", "ShipToId", "int", true),
        ];
        build_schema(&relational_input(
            DatabaseType::SqlServer,
            &tables,
            &fks,
            &pks,
            &cols,
        ))
    }

    #[test]
    fn metadata_rows_reach_the_relational_builder() {
        let s = sample();
        assert_eq!(s.node_types.len(), 2);
        assert_eq!(
            s.edge_types.len(),
            2,
            "two FKs to one table stay distinct (G13)"
        );
        assert_eq!(s.find_node_type("Customer").unwrap().key, vec!["Id"]);
    }

    #[test]
    fn apache_age_storage_is_not_a_relational_type() {
        let tables = vec![
            ("dbo".to_string(), "Customer".to_string(), false),
            ("ag_catalog".to_string(), "ag_graph".to_string(), false),
            ("flights".to_string(), "Airport".to_string(), false),
            ("flights".to_string(), "_ag_label_vertex".to_string(), false),
        ];
        let mut cols = vec![col("Customer", "Id", "int", false)];
        let mut age = col("Airport", "id", "USER-DEFINED", false);
        age.schema = "flights".into();
        cols.push(age);
        let s = build_schema(&relational_input(
            DatabaseType::Postgres,
            &tables,
            &[],
            &[],
            &cols,
        ));
        let names: Vec<_> = s.node_types.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["Customer"]);
    }

    #[test]
    fn search_goes_through_the_core_parser() {
        let s = sample();
        let found = parse_search("Customer 42", &s).unwrap();
        assert_eq!(found.spec.key, Some(vec![KeyValue::Int(42)]));
        assert!(parse_search("Nope 1", &s).is_err());
    }

    #[test]
    fn suggestions_produce_the_whole_search_text() {
        let s = sample();
        let types = search_suggestions("Cus", &s, 10);
        let first = types.first().expect("a type suggestion");
        assert!(first.replacement.starts_with("Customer"), "{first:?}");
        for sug in search_suggestions("Customer where ", &s, 10) {
            assert!(sug.replacement.starts_with("Customer where "), "{sug:?}");
        }
    }

    #[test]
    fn count_sql_quotes_every_identifier() {
        let mut s = sample();
        s.node_types[0].source = NodeSource::Table {
            table: TableRef::new(Some("my schema"), "Odd]Name"),
        };
        let sql = type_count_sql(DatabaseType::SqlServer, &s.node_types[0]).unwrap();
        assert_eq!(
            sql,
            "SELECT COUNT(*) AS row_count FROM [my schema].[Odd]]Name]"
        );
        assert!(super::super::model::gate_statement(DatabaseType::SqlServer, &sql, false).is_ok());
        assert!(type_count_sql(DatabaseType::Redis, &s.node_types[0]).is_none());
    }

    #[test]
    fn probe_statements_pass_the_read_only_gate() {
        for db in [
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            DatabaseType::Oracle,
            DatabaseType::DuckDb,
            DatabaseType::MySql,
            DatabaseType::Sqlite,
            DatabaseType::Redis,
        ] {
            for q in probe_queries(db) {
                assert!(
                    super::super::model::gate_statement(db, &q.text, false).is_ok(),
                    "{db:?}: {}",
                    q.text
                );
            }
        }
    }

    fn one_node_scene(database: &str) -> Scene {
        let scope = SourceScope::new("c", database);
        let mut scene = Scene::new(scope.clone());
        let t = scene.begin(ExpansionKind::Search, "s", vec![]);
        scene
            .apply(
                &t,
                GraphDelta {
                    nodes: vec![DeltaNode {
                        id: NodeIdentity::new(scope, "dbo.Customer", vec![KeyValue::Int(1)]),
                        type_id: TypeId::new("dbo.Customer"),
                        caption: "Acme".into(),
                        properties: serde_json::Map::new(),
                    }],
                    ..GraphDelta::default()
                },
                true,
            )
            .unwrap();
        scene
    }

    #[test]
    fn projects_round_trip_and_refuse_another_database() {
        let secret = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "k".into(),
        };
        let profile = ConnectionProfile::sql_login("test", "host", "sa", secret);
        let mut scene = one_node_scene("Sales");
        let id = scene.nodes().next().unwrap().id.canonical();
        store_positions(&mut scene, &BTreeMap::from([(id.clone(), (10.0, 20.0))]));
        let text = save_project(&scene, &profile, (0.0, 0.0, 1.0));
        let schema = sample();
        let mut fresh = Scene::new(SourceScope::new("c", "Sales"));
        match open_project(&text, &mut fresh, &schema) {
            Opened::Restored { nodes, .. } => assert_eq!(nodes, 1),
            _ => panic!("restore failed"),
        }
        assert_eq!(fresh.node(&id).unwrap().position, Some((10.0, 20.0)));
        let mut other = Scene::new(SourceScope::new("c", "Archive"));
        assert!(matches!(
            open_project(&text, &mut other, &schema),
            Opened::OtherDatabase(db) if db == "Sales"
        ));
    }

    #[test]
    fn exports_render_every_format() {
        let scene = one_node_scene("Sales");
        let schema = sample();
        let p = Perspective::default();
        let svg = SvgOptions::default();
        for f in [
            ExportFormat::Svg,
            ExportFormat::NodesCsv,
            ExportFormat::EdgesCsv,
            ExportFormat::Json,
            ExportFormat::GraphMl,
        ] {
            assert!(!export_scene(&scene, &schema, &p, f, ExportScope::Loaded, &svg).is_empty());
        }
    }
}
