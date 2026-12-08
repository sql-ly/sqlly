//! End-to-end tests over a small fixture project written to a temp dir.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use super::*;

const PROJECT_YML: &str = r#"
name: jaffle
version: '1.0'
profile: jaffle
model-paths: ["models"]
vars:
  start_date: '2024-01-01'
  jaffle:
    region: eu
models:
  jaffle:
    +materialized: view
    marts:
      +schema: marts
      +materialized: table
snapshots:
  jaffle:
    +target_schema: snapshots
"#;

const PROFILES_YML: &str = r#"
jaffle:
  target: "{{ env_var('DBT_TARGET', 'dev') }}"
  outputs:
    dev:
      type: postgres
      schema: dbt_matt
      database: warehouse
    prod:
      type: postgres
      schema: "{{ env_var('PROD_SCHEMA', 'analytics') }}"
"#;

const SOURCES_YML: &str = r#"
version: 2
sources:
  - name: raw
    schema: raw_data
    tables:
      - name: orders
      - name: customers
        identifier: customer_records
  - name: stripe
    database: payments
    tables:
      - name: charges
models:
  - name: stg_customers
    config:
      alias: customers_v2
"#;

const ORDERS_SQL: &str = "{{ config(materialized='table', alias='fct_orders') }}
select o.*, c.name
from {{ ref('stg_orders') }} o
join {{ ref('stg_customers') }} c on c.id = o.customer_id
where o.ordered_at >= '{{ var(\"start_date\") }}'
{% if is_incremental() %}
  and o.ordered_at > (select max(ordered_at) from {{ this }})
{% endif %}
";

const SNAPSHOT_SQL: &str = "{% snapshot orders_snapshot %}
{{ config(unique_key='id', strategy='timestamp', updated_at='updated_at') }}
select * from {{ source('raw', 'orders') }}
{% endsnapshot %}
";

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("jaffle");
        let fx = Fixture { _dir: dir, root };
        fx.write("dbt_project.yml", PROJECT_YML);
        fx.write("profiles.yml", PROFILES_YML);
        fx.write("models/staging/sources.yml", SOURCES_YML);
        fx.write(
            "models/staging/stg_orders.sql",
            "select * from {{ source('raw', 'orders') }}\n",
        );
        fx.write(
            "models/staging/stg_customers.sql",
            "select * from {{ source('raw', 'customers') }}\n",
        );
        fx.write("models/marts/orders.sql", ORDERS_SQL);
        fx.write(
            "models/marts/tmp_eph.sql",
            "{{ config(materialized='ephemeral') }}\nselect 1 as x\n",
        );
        fx.write(
            "models/marts/uses_eph.sql",
            "select * from {{ ref('tmp_eph') }}\n",
        );
        fx.write(
            "models/marts/uses_macro.sql",
            "select {{ dbt_utils.star(ref('orders')) }} from {{ ref('orders') }}\n",
        );
        fx.write("seeds/country_codes.csv", "code,name\nNL,Netherlands\n");
        fx.write("snapshots/orders_snapshot.sql", SNAPSHOT_SQL);
        fx
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn load_with_env(&self, env: &[(&str, &str)]) -> DbtProject {
        let options = LoadOptions {
            profiles_dirs: Vec::new(),
            env: Some(
                env.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<BTreeMap<_, _>>(),
            ),
        };
        DbtProject::load(&self.root, &options).expect("project loads")
    }

    fn load(&self) -> DbtProject {
        self.load_with_env(&[])
    }
}

fn rendered(project: &DbtProject, name: &str) -> String {
    project
        .find_ref(None, name)
        .unwrap_or_else(|| panic!("no node {name}"))
        .relation
        .render()
}

fn source_rendered(project: &DbtProject, source: &str, table: &str) -> String {
    project
        .find_source(source, table)
        .unwrap_or_else(|| panic!("no source {source}.{table}"))
        .relation
        .render()
}

#[test]
fn finds_the_project_root_from_a_nested_model() {
    let fx = Fixture::new();
    assert_eq!(
        find_project_root(&fx.path("models/marts/orders.sql")),
        Some(fx.root.clone())
    );
    assert_eq!(find_project_root(&fx.root), Some(fx.root.clone()));
    assert_eq!(find_project_root(fx.root.parent().unwrap()), None);
}

#[test]
fn reads_name_vars_and_profile_target() {
    let fx = Fixture::new();
    let project = fx.load();
    assert_eq!(project.name, "jaffle");
    assert_eq!(project.target.name.as_deref(), Some("dev"));
    assert_eq!(project.target.schema.as_deref(), Some("dbt_matt"));
    assert_eq!(project.target.database.as_deref(), Some("warehouse"));
    assert_eq!(project.target.adapter.as_deref(), Some("postgres"));
    assert_eq!(
        project.vars.get("start_date"),
        Some(&Value::Str("2024-01-01".into()))
    );
    // Project-scoped vars are flattened in.
    assert_eq!(project.vars.get("region"), Some(&Value::Str("eu".into())));
    assert!(!project.has_manifest);
}

#[test]
fn profile_target_follows_env_vars() {
    let fx = Fixture::new();
    let project = fx.load_with_env(&[("DBT_TARGET", "prod"), ("PROD_SCHEMA", "reporting")]);
    assert_eq!(project.target.name.as_deref(), Some("prod"));
    assert_eq!(project.target.schema.as_deref(), Some("reporting"));
    assert_eq!(rendered(&project, "stg_orders"), "reporting.stg_orders");
}

#[test]
fn resolves_model_seed_and_snapshot_relations() {
    let fx = Fixture::new();
    let project = fx.load();
    assert_eq!(rendered(&project, "stg_orders"), "dbt_matt.stg_orders");
    // Folder +schema appends to the target schema; in-file alias wins.
    assert_eq!(rendered(&project, "orders"), "dbt_matt_marts.fct_orders");
    // Alias from the properties .yml.
    assert_eq!(rendered(&project, "stg_customers"), "dbt_matt.customers_v2");
    assert_eq!(
        rendered(&project, "country_codes"),
        "dbt_matt.country_codes"
    );
    // Snapshot target_schema from dbt_project.yml is used verbatim.
    assert_eq!(
        rendered(&project, "orders_snapshot"),
        "snapshots.orders_snapshot"
    );
    let orders = project.find_ref(None, "orders").unwrap();
    assert_eq!(orders.kind, NodeKind::Model);
    assert_eq!(orders.materialized.as_deref(), Some("table"));
    assert_eq!(
        project
            .find_ref(None, "stg_orders")
            .unwrap()
            .materialized
            .as_deref(),
        Some("view")
    );
    assert_eq!(
        project.find_ref(None, "country_codes").unwrap().kind,
        NodeKind::Seed
    );
}

#[test]
fn resolves_sources_with_schema_identifier_and_database() {
    let fx = Fixture::new();
    let project = fx.load();
    assert_eq!(
        source_rendered(&project, "raw", "orders"),
        "raw_data.orders"
    );
    assert_eq!(
        source_rendered(&project, "raw", "customers"),
        "raw_data.customer_records"
    );
    // No schema: dbt uses the source name.
    assert_eq!(
        source_rendered(&project, "stripe", "charges"),
        "payments.stripe.charges"
    );
    assert_eq!(project.source_names(), vec!["raw", "stripe"]);
    let tables: Vec<&str> = project
        .source_tables("raw")
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(tables, vec!["customers", "orders"]);
}

#[test]
fn without_a_profile_relations_fall_back_to_custom_schema_or_bare_names() {
    let fx = Fixture::new();
    fs::remove_file(fx.path("profiles.yml")).unwrap();
    let project = fx.load();
    assert_eq!(project.target.schema, None);
    assert_eq!(project.target.profile_name.as_deref(), Some("jaffle"));
    assert_eq!(rendered(&project, "stg_orders"), "stg_orders");
    assert_eq!(rendered(&project, "orders"), "marts.fct_orders");
}

#[test]
fn profiles_are_read_from_the_configured_profiles_dirs() {
    let fx = Fixture::new();
    fs::remove_file(fx.path("profiles.yml")).unwrap();
    let elsewhere = fx.root.parent().unwrap().join("dot-dbt");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("profiles.yml"), PROFILES_YML).unwrap();
    let options = LoadOptions {
        profiles_dirs: vec![elsewhere],
        env: Some(BTreeMap::new()),
    };
    let project = DbtProject::load(&fx.root, &options).unwrap();
    assert_eq!(project.target.schema.as_deref(), Some("dbt_matt"));
}

#[test]
fn manifest_relation_names_win_and_add_package_nodes() {
    let fx = Fixture::new();
    fx.write(
        "target/manifest.json",
        r#"{
          "nodes": {
            "model.jaffle.orders": {
              "resource_type": "model", "name": "orders", "package_name": "jaffle",
              "database": "warehouse", "schema": "prod_marts", "alias": "fct_orders",
              "relation_name": "\"warehouse\".\"prod_marts\".\"fct_orders\"",
              "original_file_path": "models/marts/orders.sql",
              "config": {"materialized": "table"}
            },
            "model.utils.calendar": {
              "resource_type": "model", "name": "calendar", "package_name": "utils",
              "database": "warehouse", "schema": "dbt_matt", "alias": "calendar",
              "relation_name": "\"warehouse\".\"dbt_matt\".\"calendar\"",
              "original_file_path": "models/calendar.sql"
            },
            "test.jaffle.not_null": {"resource_type": "test", "name": "not_null"}
          },
          "sources": {
            "source.jaffle.raw.orders": {
              "source_name": "raw", "name": "orders", "identifier": "orders",
              "schema": "raw_data", "database": "warehouse",
              "relation_name": "\"warehouse\".\"raw_data\".\"orders\""
            }
          }
        }"#,
    );
    let project = fx.load();
    assert!(project.has_manifest);
    assert_eq!(
        rendered(&project, "orders"),
        "\"warehouse\".\"prod_marts\".\"fct_orders\""
    );
    // Nodes the manifest doesn't list keep their computed relation.
    assert_eq!(rendered(&project, "stg_orders"), "dbt_matt.stg_orders");
    let calendar = project.find_ref(Some("utils"), "calendar").unwrap();
    assert_eq!(
        calendar.path.as_deref(),
        Some(fx.path("dbt_packages/utils/models/calendar.sql").as_path())
    );
    assert!(project.find_ref(None, "not_null").is_none());
    assert_eq!(
        source_rendered(&project, "raw", "orders"),
        "\"warehouse\".\"raw_data\".\"orders\""
    );
}

#[test]
fn compiles_a_model_with_refs_vars_this_and_incremental_branch() {
    let fx = Fixture::new();
    let project = fx.load();
    let file = fx.path("models/marts/orders.sql");
    let compiled = compile_model(&project, &file, ORDERS_SQL).unwrap();
    assert_eq!(
        compiled,
        CompiledModel::Rendered(
            "select o.*, c.name
from dbt_matt.stg_orders o
join dbt_matt.customers_v2 c on c.id = o.customer_id
where o.ordered_at >= '2024-01-01'"
                .into()
        )
    );
}

#[test]
fn compiles_unsaved_editor_text_not_the_file_on_disk() {
    let fx = Fixture::new();
    let project = fx.load();
    let file = fx.path("models/staging/stg_orders.sql");
    let compiled = compile_model(&project, &file, "select id from {{ this }}").unwrap();
    assert_eq!(compiled.sql(), "select id from dbt_matt.stg_orders");
}

#[test]
fn compiles_a_snapshot_body() {
    let fx = Fixture::new();
    let project = fx.load();
    let file = fx.path("snapshots/orders_snapshot.sql");
    let compiled = compile_model(&project, &file, SNAPSHOT_SQL).unwrap();
    assert_eq!(compiled.sql(), "select * from raw_data.orders");
}

#[test]
fn unsupported_models_fall_back_to_dbt_compile_output() {
    let fx = Fixture::new();
    let project = fx.load();
    let file = fx.path("models/marts/uses_macro.sql");
    let src = fs::read_to_string(&file).unwrap();
    assert_eq!(
        compile_model(&project, &file, &src),
        Err(RenderError::Unsupported("dbt_utils.star()".into()))
    );
    fx.write(
        "target/compiled/jaffle/models/marts/uses_macro.sql",
        "select \"id\", \"total\" from \"warehouse\".\"dbt_matt_marts\".\"fct_orders\"\n",
    );
    match compile_model(&project, &file, &src).unwrap() {
        CompiledModel::FromDbtCompile { sql, path, reason } => {
            assert_eq!(
                sql,
                "select \"id\", \"total\" from \"warehouse\".\"dbt_matt_marts\".\"fct_orders\""
            );
            assert_eq!(
                path,
                fx.path("target/compiled/jaffle/models/marts/uses_macro.sql")
            );
            assert_eq!(reason, RenderError::Unsupported("dbt_utils.star()".into()));
        }
        other => panic!("expected the dbt compile fallback, got {other:?}"),
    }
}

#[test]
fn refs_to_ephemeral_and_unknown_models_are_reported() {
    let fx = Fixture::new();
    let project = fx.load();
    let file = fx.path("models/marts/uses_eph.sql");
    assert_eq!(
        compile_model(&project, &file, "select * from {{ ref('tmp_eph') }}"),
        Err(RenderError::EphemeralRef("tmp_eph".into()))
    );
    assert_eq!(
        compile_model(&project, &file, "select * from {{ ref('nope') }}"),
        Err(RenderError::UnknownRef("nope".into()))
    );
    assert_eq!(
        compile_model(&project, &file, "select * from {{ source('raw', 'nope') }}"),
        Err(RenderError::UnknownSource("raw".into(), "nope".into()))
    );
}

fn newline_offsets(s: &str) -> Vec<usize> {
    s.match_indices('\n').map(|(i, _)| i).collect()
}

#[test]
fn analysis_text_keeps_offsets_and_substitutes_relations() {
    let fx = Fixture::new();
    let project = fx.load();
    let file = fx.path("models/marts/orders.sql");
    let this = project.this_relation(&file);
    let text = analysis_text(ORDERS_SQL, &project, this.as_ref());
    assert_eq!(text.len(), ORDERS_SQL.len());
    assert_eq!(newline_offsets(&text), newline_offsets(ORDERS_SQL));
    let ref_at = ORDERS_SQL.find("{{ ref('stg_orders') }}").unwrap();
    assert!(text[ref_at..].starts_with("dbt_matt.stg_orders "));
    let customers_at = ORDERS_SQL.find("{{ ref('stg_customers') }}").unwrap();
    assert!(text[customers_at..].starts_with("dbt_matt.customers_v2 "));
    let var_at = ORDERS_SQL.find("{{ var(").unwrap();
    assert!(text[var_at..].starts_with("2024-01-01 "));
    // config() and statement tags vanish; no Jinja is left behind.
    assert!(text.starts_with(&" ".repeat(20)));
    assert!(!text.contains("{{") && !text.contains("{%") && !text.contains("}}"));
    // The `this` inside the incremental branch still names the model.
    let this_at = ORDERS_SQL.find("{{ this }}").unwrap();
    assert!(text[this_at..].starts_with("fct_orders"));
}

#[test]
fn analysis_text_uses_shorter_spellings_when_the_tag_is_too_narrow() {
    let fx = Fixture::new();
    fx.write(
        "target/manifest.json",
        r#"{"nodes": {"model.jaffle.stg_orders": {
            "resource_type": "model", "name": "stg_orders", "package_name": "jaffle",
            "database": "warehouse", "schema": "dbt_matt", "alias": "stg_orders",
            "relation_name": "\"warehouse\".\"dbt_matt\".\"stg_orders\""}}}"#,
    );
    let project = fx.load();
    let src = "select * from {{ref('stg_orders')}}";
    let text = analysis_text(src, &project, None);
    assert_eq!(text.len(), src.len());
    assert_eq!(text, "select * from dbt_matt.stg_orders  ");
}

#[test]
fn analysis_text_leaves_plain_sql_alone_and_blanks_unknown_expressions() {
    let fx = Fixture::new();
    let project = fx.load();
    let plain = "select 1 from t";
    assert!(matches!(
        analysis_text(plain, &project, None),
        std::borrow::Cow::Borrowed(_)
    ));
    let src = "select {{ dbt_utils.star(ref('orders')) }}, {# c #} x\nfrom t";
    let text = analysis_text(src, &project, None);
    assert_eq!(text.len(), src.len());
    assert!(text.starts_with("select NULL "));
    assert!(text.contains("x\nfrom t"));
}

#[test]
fn analysis_text_keeps_multibyte_text_valid() {
    let fx = Fixture::new();
    let project = fx.load();
    let src = "select 'é' {# ünïcode #} from {{ ref('stg_orders') }}";
    let text = analysis_text(src, &project, None);
    assert_eq!(text.len(), src.len());
    assert!(text.starts_with("select 'é' "));
}

#[test]
fn definitions_point_at_model_files_and_source_yml() {
    let fx = Fixture::new();
    let project = fx.load();
    let src = "select * from {{ ref('orders') }} join {{ source('raw', 'orders') }}";
    let model = call_at(src, src.find("ref").unwrap()).unwrap();
    assert_eq!(
        model.definition_path(&project),
        Some(fx.path("models/marts/orders.sql"))
    );
    let source = call_at(src, src.find("source").unwrap()).unwrap();
    assert_eq!(
        source.definition_path(&project),
        Some(fx.path("models/staging/sources.yml"))
    );
}

#[test]
fn ref_completion_candidates_cover_models_seeds_and_snapshots() {
    let fx = Fixture::new();
    let project = fx.load();
    let names: Vec<&str> = project
        .ref_names()
        .iter()
        .map(|n| n.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "country_codes",
            "orders",
            "orders_snapshot",
            "stg_customers",
            "stg_orders",
            "tmp_eph",
            "uses_eph",
            "uses_macro",
        ]
    );
}

#[test]
fn this_resolves_for_a_model_created_after_loading() {
    let fx = Fixture::new();
    let project = fx.load();
    fx.write("models/marts/new_model.sql", "select 1");
    let file = fx.path("models/marts/new_model.sql");
    assert_eq!(
        project.this_relation(&file).map(|r| r.render()),
        Some("dbt_matt_marts.new_model".into())
    );
    assert_eq!(project.this_relation(&fx.path("analyses/x.sql")), None);
}

#[test]
fn fingerprint_changes_when_the_manifest_or_model_folders_change() {
    let fx = Fixture::new();
    let project = fx.load();
    let before = project.fingerprint();
    // Directory mtimes have coarse resolution on some filesystems.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fx.write("target/manifest.json", "{}");
    assert_ne!(project.fingerprint(), before);
    let after_manifest = project.fingerprint();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fx.write("models/staging/stg_new.sql", "select 1");
    assert_ne!(project.fingerprint(), after_manifest);
}

#[test]
fn a_project_without_a_name_fails_to_load() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("dbt_project.yml"), "version: 2\n").unwrap();
    assert!(DbtProject::load(dir.path(), &LoadOptions::default()).is_err());
    let broken = tempfile::tempdir().unwrap();
    fs::write(broken.path().join("dbt_project.yml"), "name: [unclosed\n").unwrap();
    assert!(DbtProject::load(broken.path(), &LoadOptions::default()).is_err());
}
