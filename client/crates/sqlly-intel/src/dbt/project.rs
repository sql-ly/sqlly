//! Reading a dbt project from disk: `dbt_project.yml`, the profile's
//! target, model/seed/snapshot files, source and model properties in
//! `.yml` files, and `target/manifest.json` when a `dbt compile` or
//! `dbt run` has written one. The manifest is authoritative: when it names
//! a node's relation, that text wins over anything computed here.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use yaml_rust2::{Yaml, YamlLoader};

use super::render::{RenderContext, Value, render_text_with_env};
use super::template::{TagKind, parse_expr, scan_tags, statement_parts};

/// Upper bound on files walked under a project's model/seed/snapshot
/// directories, so a mis-detected giant folder cannot stall loading.
const MAX_PROJECT_FILES: usize = 20_000;
/// How many parent folders [`find_project_root`] climbs.
const MAX_ROOT_DEPTH: usize = 32;

/// A database relation a `ref()`, `source()` or `this` stands for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Relation {
    pub database: Option<String>,
    pub schema: Option<String>,
    pub identifier: String,
    /// The manifest's `relation_name`, used verbatim when present.
    pub rendered: Option<String>,
}

impl Relation {
    /// The SQL text for this relation: the manifest's spelling when known,
    /// otherwise the configured parts joined with dots.
    pub fn render(&self) -> String {
        if let Some(rendered) = &self.rendered {
            return rendered.clone();
        }
        let mut parts: Vec<&str> = Vec::new();
        if let Some(db) = self.database.as_deref().filter(|s| !s.is_empty()) {
            parts.push(db);
        }
        if let Some(schema) = self.schema.as_deref().filter(|s| !s.is_empty()) {
            parts.push(schema);
        }
        parts.push(&self.identifier);
        parts.join(".")
    }

    /// Spellings from most to least qualified, for callers that must fit
    /// the relation into a fixed width.
    pub fn spellings(&self) -> Vec<String> {
        let mut out = vec![self.render()];
        if let Some(schema) = self.schema.as_deref().filter(|s| !s.is_empty()) {
            out.push(format!("{schema}.{}", self.identifier));
        }
        out.push(self.identifier.clone());
        out.dedup();
        out
    }
}

/// The kind of node a `ref()` can point at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Model,
    Seed,
    Snapshot,
}

/// A model, seed or snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbtNode {
    pub name: String,
    pub kind: NodeKind,
    /// The dbt package that defines it (the project's own name for local
    /// nodes; a dependency's name for nodes only the manifest knows).
    pub package: String,
    /// Absolute path of the defining file, when known.
    pub path: Option<PathBuf>,
    pub relation: Relation,
    /// `materialized` config, when set (`ephemeral` models have no table).
    pub materialized: Option<String>,
}

/// One table of a dbt source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbtSourceTable {
    pub source: String,
    pub name: String,
    /// The `.yml` file that declares it, when known.
    pub path: Option<PathBuf>,
    pub relation: Relation,
}

/// The profile target dbt would run against (`profiles.yml`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DbtTarget {
    pub name: Option<String>,
    pub schema: Option<String>,
    pub database: Option<String>,
    pub adapter: Option<String>,
    pub profile_name: Option<String>,
}

/// Where to look for `profiles.yml` and how to read environment variables.
/// Tests pass explicit values; the app uses [`LoadOptions::from_environment`].
#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    /// Folders searched for `profiles.yml` after the project root, in order.
    pub profiles_dirs: Vec<PathBuf>,
    /// Environment overrides for `env_var()`. `None` reads the process
    /// environment.
    pub env: Option<BTreeMap<String, String>>,
}

impl LoadOptions {
    /// `$DBT_PROFILES_DIR`, then `~/.dbt`, reading the real environment.
    pub fn from_environment() -> Self {
        let mut dirs = Vec::new();
        if let Some(dir) = std::env::var_os("DBT_PROFILES_DIR") {
            dirs.push(PathBuf::from(dir));
        }
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        if let Some(home) = home {
            dirs.push(PathBuf::from(home).join(".dbt"));
        }
        Self {
            profiles_dirs: dirs,
            env: None,
        }
    }
}

/// A loaded dbt project.
#[derive(Debug, Clone)]
pub struct DbtProject {
    pub root: PathBuf,
    pub name: String,
    pub target: DbtTarget,
    pub vars: BTreeMap<String, Value>,
    pub model_paths: Vec<PathBuf>,
    pub target_path: PathBuf,
    pub nodes: Vec<DbtNode>,
    pub sources: Vec<DbtSourceTable>,
    /// True when `target/manifest.json` was read.
    pub has_manifest: bool,
    /// Environment overrides the project was loaded with (for rendering).
    pub env: Option<BTreeMap<String, String>>,
    /// The `models:` config tree from `dbt_project.yml`, for files added
    /// after the scan.
    models_tree: Option<Yaml>,
    /// Files and folders whose modification times decide whether the
    /// project must be reloaded.
    watched: Vec<PathBuf>,
}

/// The folder holding the `dbt_project.yml` that owns `file`, if any.
pub fn find_project_root(file: &Path) -> Option<PathBuf> {
    let start = if file.is_dir() {
        Some(file)
    } else {
        file.parent()
    };
    let mut dir = start;
    let mut depth = 0;
    while let Some(current) = dir {
        if depth > MAX_ROOT_DEPTH {
            break;
        }
        if current.join("dbt_project.yml").is_file() {
            return Some(current.to_path_buf());
        }
        dir = current.parent();
        depth += 1;
    }
    None
}

fn load_yaml(path: &Path) -> Result<Option<Yaml>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    let docs =
        YamlLoader::load_from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?;
    Ok(docs.into_iter().next())
}

/// Convert a YAML node into a renderer value.
pub(crate) fn yaml_to_value(yaml: &Yaml) -> Value {
    match yaml {
        Yaml::String(s) => Value::Str(s.clone()),
        Yaml::Integer(i) => Value::Num(i.to_string()),
        Yaml::Real(r) => Value::Num(r.clone()),
        Yaml::Boolean(b) => Value::Bool(*b),
        Yaml::Array(items) => Value::List(items.iter().map(yaml_to_value).collect()),
        Yaml::Hash(map) => Value::Dict(
            map.iter()
                .filter_map(|(k, v)| yaml_key(k).map(|k| (k, yaml_to_value(v))))
                .collect(),
        ),
        Yaml::Null | Yaml::Alias(_) | Yaml::BadValue => Value::None,
    }
}

fn yaml_key(key: &Yaml) -> Option<String> {
    match key {
        Yaml::String(s) => Some(s.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        Yaml::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

fn get<'a>(yaml: &'a Yaml, key: &str) -> Option<&'a Yaml> {
    match yaml {
        Yaml::Hash(map) => map
            .iter()
            .find(|(k, _)| matches!(k, Yaml::String(s) if s == key))
            .map(|(_, v)| v),
        _ => None,
    }
}

fn get_str(yaml: &Yaml, key: &str) -> Option<String> {
    match get(yaml, key)? {
        Yaml::String(s) => Some(s.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        Yaml::Real(r) => Some(r.clone()),
        Yaml::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

fn get_str_list(yaml: &Yaml, key: &str) -> Option<Vec<String>> {
    match get(yaml, key)? {
        Yaml::Array(items) => Some(
            items
                .iter()
                .filter_map(|item| match item {
                    Yaml::String(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
        ),
        Yaml::String(s) => Some(vec![s.clone()]),
        _ => None,
    }
}

/// The handful of configs that decide where a node lands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeConfig {
    pub alias: Option<String>,
    pub schema: Option<String>,
    pub database: Option<String>,
    pub materialized: Option<String>,
    /// Snapshot-only: `target_schema`, used verbatim.
    pub target_schema: Option<String>,
    pub target_database: Option<String>,
}

impl NodeConfig {
    /// Fill unset fields from `lower` (a lower-precedence source).
    fn or(mut self, lower: &NodeConfig) -> NodeConfig {
        self.alias = self.alias.or_else(|| lower.alias.clone());
        self.schema = self.schema.or_else(|| lower.schema.clone());
        self.database = self.database.or_else(|| lower.database.clone());
        self.materialized = self.materialized.or_else(|| lower.materialized.clone());
        self.target_schema = self.target_schema.or_else(|| lower.target_schema.clone());
        self.target_database = self
            .target_database
            .or_else(|| lower.target_database.clone());
        self
    }

    fn set(&mut self, key: &str, value: Option<String>) {
        let Some(value) = value else { return };
        match key {
            "alias" => self.alias = Some(value),
            "schema" => self.schema = Some(value),
            "database" | "project" => self.database = Some(value),
            "materialized" => self.materialized = Some(value),
            "target_schema" => self.target_schema = Some(value),
            "target_database" => self.target_database = Some(value),
            _ => {}
        }
    }

    fn from_yaml_map(yaml: &Yaml) -> NodeConfig {
        let mut config = NodeConfig::default();
        if let Yaml::Hash(map) = yaml {
            for (k, v) in map {
                if let (Some(key), Some(value)) = (yaml_key(k), scalar(v)) {
                    config.set(key.trim_start_matches('+'), Some(value));
                }
            }
        }
        config
    }
}

fn scalar(yaml: &Yaml) -> Option<String> {
    match yaml {
        Yaml::String(s) => Some(s.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        Yaml::Real(r) => Some(r.clone()),
        Yaml::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Configs from a `models:` / `seeds:` / `snapshots:` tree in
/// `dbt_project.yml` that apply to the file at `rel_dirs` (its folder path
/// relative to the resource directory). Deeper folders win.
fn tree_config(tree: Option<&Yaml>, project: &str, rel_dirs: &[String]) -> NodeConfig {
    let mut config = NodeConfig::default();
    let Some(tree) = tree else { return config };
    let Some(mut level) = get(tree, project) else {
        return config;
    };
    apply_level(&mut config, level);
    for dir in rel_dirs {
        match get(level, dir) {
            Some(next @ Yaml::Hash(_)) => {
                level = next;
                apply_level(&mut config, level);
            }
            _ => break,
        }
    }
    config
}

fn apply_level(config: &mut NodeConfig, level: &Yaml) {
    let Yaml::Hash(map) = level else { return };
    for (k, v) in map {
        let Some(key) = yaml_key(k) else { continue };
        if let Some(value) = scalar(v) {
            config.set(key.trim_start_matches('+'), Some(value));
        }
    }
}

/// `config(...)` keyword arguments written in a model file.
pub fn file_config(sql: &str) -> NodeConfig {
    let mut config = NodeConfig::default();
    for tag in scan_tags(sql) {
        let inner = &sql[tag.inner.clone()];
        let expr_src = match tag.kind {
            TagKind::Expression => inner,
            TagKind::Statement => {
                let (keyword, _) = statement_parts(inner);
                if keyword != "config" {
                    continue;
                }
                inner.trim()
            }
            TagKind::Comment => continue,
        };
        let Ok(expr) = parse_expr(expr_src) else {
            continue;
        };
        if expr.call_name() != Some("config") {
            continue;
        }
        if let super::template::Expr::Call { kwargs, .. } = &expr {
            for (key, value) in kwargs {
                if let super::template::Expr::Str(s) = value {
                    config.set(key, Some(s.clone()));
                }
            }
        }
    }
    config
}

/// `{% snapshot name %}` blocks in a snapshot file.
fn snapshot_names(sql: &str) -> Vec<String> {
    scan_tags(sql)
        .into_iter()
        .filter(|tag| tag.kind == TagKind::Statement)
        .filter_map(|tag| {
            let (keyword, rest) = statement_parts(&sql[tag.inner.clone()]);
            (keyword == "snapshot" && !rest.is_empty())
                .then(|| rest.split_whitespace().next().unwrap_or(rest).to_string())
        })
        .collect()
}

struct Walked {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

fn walk(dir: &Path, out: &mut Walked) {
    if out.files.len() >= MAX_PROJECT_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    out.dirs.push(dir.to_path_buf());
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            walk(&path, out);
        } else if kind.is_file() {
            out.files.push(path);
            if out.files.len() >= MAX_PROJECT_FILES {
                return;
            }
        }
    }
}

fn extension_is(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn rel_dirs(base: &Path, file: &Path) -> Vec<String> {
    file.parent()
        .and_then(|parent| parent.strip_prefix(base).ok())
        .map(|rel| {
            rel.components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

impl DbtProject {
    /// Load the project rooted at `root` (the folder holding
    /// `dbt_project.yml`).
    pub fn load(root: &Path, options: &LoadOptions) -> Result<DbtProject, String> {
        let project_file = root.join("dbt_project.yml");
        let doc = load_yaml(&project_file)?
            .ok_or_else(|| format!("{} not found", project_file.display()))?;
        let name =
            get_str(&doc, "name").ok_or_else(|| "dbt_project.yml has no name".to_string())?;
        let profile_name = get_str(&doc, "profile");
        let paths = |key: &str, legacy: Option<&str>, default: &str| -> Vec<PathBuf> {
            get_str_list(&doc, key)
                .or_else(|| legacy.and_then(|l| get_str_list(&doc, l)))
                .unwrap_or_else(|| vec![default.to_string()])
                .into_iter()
                .map(|p| root.join(p))
                .collect()
        };
        let model_paths = paths("model-paths", Some("source-paths"), "models");
        let seed_paths = paths("seed-paths", Some("data-paths"), "seeds");
        let snapshot_paths = paths("snapshot-paths", None, "snapshots");
        let target_path =
            root.join(get_str(&doc, "target-path").unwrap_or_else(|| "target".into()));

        let mut vars = BTreeMap::new();
        if let Some(Value::Dict(entries)) = get(&doc, "vars").map(yaml_to_value) {
            for (key, value) in entries {
                // Project-scoped vars (`vars: {my_project: {...}}`) apply
                // to this project's models like global ones.
                match (key == name, value) {
                    (true, Value::Dict(scoped)) => vars.extend(scoped),
                    (_, value) => {
                        vars.insert(key, value);
                    }
                }
            }
        }

        let mut watched = vec![project_file.clone(), target_path.join("manifest.json")];
        let target = profile_name
            .as_deref()
            .map(|profile| read_target(root, profile, options, &mut watched))
            .unwrap_or_default();

        let mut project = DbtProject {
            root: root.to_path_buf(),
            name: name.clone(),
            target,
            vars,
            model_paths: model_paths.clone(),
            target_path,
            nodes: Vec::new(),
            sources: Vec::new(),
            has_manifest: false,
            env: options.env.clone(),
            models_tree: get(&doc, "models").cloned(),
            watched: Vec::new(),
        };

        let models_tree = get(&doc, "models");
        let seeds_tree = get(&doc, "seeds");
        let snapshots_tree = get(&doc, "snapshots");
        let mut yml_configs: BTreeMap<String, NodeConfig> = BTreeMap::new();
        // (name, file, in-file config(), dbt_project.yml tree config)
        let mut pending_models: Vec<(String, PathBuf, NodeConfig, NodeConfig)> = Vec::new();

        for base in &model_paths {
            let mut walked = Walked {
                files: Vec::new(),
                dirs: Vec::new(),
            };
            walk(base, &mut walked);
            watched.extend(walked.dirs);
            for file in walked.files {
                if extension_is(&file, &["sql"]) {
                    let sql = std::fs::read_to_string(&file).unwrap_or_default();
                    let tree = tree_config(models_tree, &name, &rel_dirs(base, &file));
                    pending_models.push((stem(&file), file, file_config(&sql), tree));
                } else if extension_is(&file, &["yml", "yaml"]) {
                    let Ok(Some(yaml)) = load_yaml(&file) else {
                        continue;
                    };
                    project.read_sources(&yaml, &file);
                    if let Some(Yaml::Array(models)) = get(&yaml, "models") {
                        for model in models {
                            if let (Some(model_name), Some(config)) =
                                (get_str(model, "name"), get(model, "config"))
                            {
                                yml_configs.insert(model_name, NodeConfig::from_yaml_map(config));
                            }
                        }
                    }
                }
            }
        }
        for (model_name, file, in_file, tree) in pending_models {
            // In-file config() beats a properties .yml, which beats the
            // dbt_project.yml tree.
            let config = match yml_configs.get(&model_name) {
                Some(yml) => in_file.or(yml).or(&tree),
                None => in_file.or(&tree),
            };
            let relation = project.node_relation(&model_name, &config);
            project.nodes.push(DbtNode {
                name: model_name,
                kind: NodeKind::Model,
                package: name.clone(),
                path: Some(file),
                relation,
                materialized: config.materialized,
            });
        }

        for base in &seed_paths {
            let mut walked = Walked {
                files: Vec::new(),
                dirs: Vec::new(),
            };
            walk(base, &mut walked);
            watched.extend(walked.dirs);
            for file in walked
                .files
                .into_iter()
                .filter(|f| extension_is(f, &["csv"]))
            {
                let seed_name = stem(&file);
                let config = tree_config(seeds_tree, &name, &rel_dirs(base, &file));
                let relation = project.node_relation(&seed_name, &config);
                project.nodes.push(DbtNode {
                    name: seed_name,
                    kind: NodeKind::Seed,
                    package: name.clone(),
                    path: Some(file),
                    relation,
                    materialized: Some("seed".into()),
                });
            }
        }

        for base in &snapshot_paths {
            let mut walked = Walked {
                files: Vec::new(),
                dirs: Vec::new(),
            };
            walk(base, &mut walked);
            watched.extend(walked.dirs);
            for file in walked
                .files
                .into_iter()
                .filter(|f| extension_is(f, &["sql"]))
            {
                let sql = std::fs::read_to_string(&file).unwrap_or_default();
                let config = file_config(&sql).or(&tree_config(
                    snapshots_tree,
                    &name,
                    &rel_dirs(base, &file),
                ));
                for snapshot in snapshot_names(&sql) {
                    let relation = match &config.target_schema {
                        Some(schema) => Relation {
                            database: config.target_database.clone(),
                            schema: Some(schema.clone()),
                            identifier: config.alias.clone().unwrap_or_else(|| snapshot.clone()),
                            rendered: None,
                        },
                        None => project.node_relation(&snapshot, &config),
                    };
                    project.nodes.push(DbtNode {
                        name: snapshot,
                        kind: NodeKind::Snapshot,
                        package: name.clone(),
                        path: Some(file.clone()),
                        relation,
                        materialized: Some("snapshot".into()),
                    });
                }
            }
        }

        project.apply_manifest();
        watched.sort();
        watched.dedup();
        project.watched = watched;
        Ok(project)
    }

    /// dbt's default `generate_schema_name`: a custom schema is appended
    /// to the target schema; without one the target schema is used.
    fn node_relation(&self, name: &str, config: &NodeConfig) -> Relation {
        let schema = match (&config.schema, &self.target.schema) {
            (Some(custom), Some(target)) => Some(format!("{target}_{}", custom.trim())),
            (Some(custom), None) => Some(custom.trim().to_string()),
            (None, target) => target.clone(),
        };
        Relation {
            database: config.database.clone(),
            schema,
            identifier: config.alias.clone().unwrap_or_else(|| name.to_string()),
            rendered: None,
        }
    }

    fn read_sources(&mut self, yaml: &Yaml, file: &Path) {
        let Some(Yaml::Array(sources)) = get(yaml, "sources") else {
            return;
        };
        for source in sources {
            let Some(source_name) = get_str(source, "name") else {
                continue;
            };
            let database = get_str(source, "database").or_else(|| get_str(source, "project"));
            let schema = get_str(source, "schema")
                .or_else(|| get_str(source, "dataset"))
                .unwrap_or_else(|| source_name.clone());
            let Some(Yaml::Array(tables)) = get(source, "tables") else {
                continue;
            };
            for table in tables {
                let Some(table_name) = get_str(table, "name") else {
                    continue;
                };
                let identifier = get_str(table, "identifier").unwrap_or_else(|| table_name.clone());
                self.sources.push(DbtSourceTable {
                    source: source_name.clone(),
                    name: table_name,
                    path: Some(file.to_path_buf()),
                    relation: Relation {
                        database: self.render_config_value(database.clone()),
                        schema: self.render_config_value(Some(schema.clone())),
                        identifier: self
                            .render_config_value(Some(identifier))
                            .unwrap_or_default(),
                        rendered: None,
                    },
                });
            }
        }
    }

    /// Source fields may themselves be Jinja (`"{{ var('raw_schema') }}"`).
    fn render_config_value(&self, value: Option<String>) -> Option<String> {
        let value = value?;
        if !super::template::has_jinja(&value) {
            return Some(value);
        }
        let ctx = RenderContext::for_project(self, None);
        Some(super::render::render(&value, &ctx).map_or(value, |s| s.trim().to_string()))
    }

    /// Overlay `target/manifest.json`: its `relation_name` for every node
    /// and source it lists, plus nodes from installed packages.
    fn apply_manifest(&mut self) {
        let path = self.target_path.join("manifest.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&text) else {
            return;
        };
        self.has_manifest = true;
        let field = |node: &serde_json::Value, key: &str| -> Option<String> {
            node.get(key)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .filter(|s| !s.is_empty())
        };
        if let Some(nodes) = manifest.get("nodes").and_then(|n| n.as_object()) {
            for node in nodes.values() {
                let kind = match node.get("resource_type").and_then(|v| v.as_str()) {
                    Some("model") => NodeKind::Model,
                    Some("seed") => NodeKind::Seed,
                    Some("snapshot") => NodeKind::Snapshot,
                    _ => continue,
                };
                let Some(node_name) = field(node, "name") else {
                    continue;
                };
                let package = field(node, "package_name").unwrap_or_else(|| self.name.clone());
                let relation = Relation {
                    database: field(node, "database"),
                    schema: field(node, "schema"),
                    identifier: field(node, "alias").unwrap_or_else(|| node_name.clone()),
                    rendered: field(node, "relation_name"),
                };
                let materialized = node
                    .get("config")
                    .and_then(|c| c.get("materialized"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let existing = self
                    .nodes
                    .iter_mut()
                    .find(|n| n.name == node_name && n.package == package && n.kind == kind);
                match existing {
                    Some(existing) => {
                        existing.relation = relation;
                        if materialized.is_some() {
                            existing.materialized = materialized;
                        }
                    }
                    None => {
                        let path = field(node, "original_file_path").map(|p| {
                            let base = if package == self.name {
                                self.root.clone()
                            } else {
                                self.root.join("dbt_packages").join(&package)
                            };
                            base.join(p)
                        });
                        self.nodes.push(DbtNode {
                            name: node_name,
                            kind,
                            package,
                            path,
                            relation,
                            materialized,
                        });
                    }
                }
            }
        }
        if let Some(sources) = manifest.get("sources").and_then(|n| n.as_object()) {
            for source in sources.values() {
                let (Some(source_name), Some(table)) =
                    (field(source, "source_name"), field(source, "name"))
                else {
                    continue;
                };
                let relation = Relation {
                    database: field(source, "database"),
                    schema: field(source, "schema"),
                    identifier: field(source, "identifier").unwrap_or_else(|| table.clone()),
                    rendered: field(source, "relation_name"),
                };
                match self
                    .sources
                    .iter_mut()
                    .find(|s| s.source == source_name && s.name == table)
                {
                    Some(existing) => existing.relation = relation,
                    None => {
                        let path = field(source, "original_file_path").map(|p| self.root.join(p));
                        self.sources.push(DbtSourceTable {
                            source: source_name,
                            name: table,
                            path,
                            relation,
                        });
                    }
                }
            }
        }
    }

    /// The node `ref(name)` / `ref(package, name)` points at. A local node
    /// wins over a same-named package node, as in dbt.
    pub fn find_ref(&self, package: Option<&str>, name: &str) -> Option<&DbtNode> {
        let matches = |n: &&DbtNode| n.name == name && package.is_none_or(|p| n.package == p);
        self.nodes
            .iter()
            .filter(matches)
            .find(|n| n.package == self.name)
            .or_else(|| self.nodes.iter().find(matches))
    }

    pub fn find_source(&self, source: &str, table: &str) -> Option<&DbtSourceTable> {
        self.sources
            .iter()
            .find(|s| s.source == source && s.name == table)
    }

    /// The node defined by `file` (a model or snapshot file in this project).
    pub fn node_for_file(&self, file: &Path) -> Option<&DbtNode> {
        self.nodes
            .iter()
            .find(|n| n.path.as_deref().is_some_and(|p| same_file(p, file)))
    }

    /// The relation `{{ this }}` means in `file`.
    pub fn this_relation(&self, file: &Path) -> Option<Relation> {
        if let Some(node) = self.node_for_file(file) {
            return Some(node.relation.clone());
        }
        let base = self
            .model_paths
            .iter()
            .find(|base| file.starts_with(base))?;
        let sql = std::fs::read_to_string(file).unwrap_or_default();
        let tree = tree_config(self.models_tree.as_ref(), &self.name, &rel_dirs(base, file));
        Some(self.node_relation(&stem(file), &file_config(&sql).or(&tree)))
    }

    /// `target/compiled/<project>/<path>` for a file in this project:
    /// where `dbt compile` writes the rendered SQL.
    pub fn compiled_path_for(&self, file: &Path) -> Option<PathBuf> {
        let rel = file.strip_prefix(&self.root).ok()?;
        Some(self.target_path.join("compiled").join(&self.name).join(rel))
    }

    /// Names a `ref('…')` can complete to, sorted and de-duplicated.
    pub fn ref_names(&self) -> Vec<&DbtNode> {
        let mut nodes: Vec<&DbtNode> = self.nodes.iter().collect();
        nodes.sort_by(|a, b| a.name.cmp(&b.name).then(a.package.cmp(&b.package)));
        nodes.dedup_by(|a, b| a.name == b.name);
        nodes
    }

    /// Distinct source names, sorted.
    pub fn source_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.sources.iter().map(|s| s.source.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Tables of one source, sorted.
    pub fn source_tables(&self, source: &str) -> Vec<&DbtSourceTable> {
        let mut tables: Vec<&DbtSourceTable> =
            self.sources.iter().filter(|s| s.source == source).collect();
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        tables
    }

    /// Modification times of everything the loaded state depends on. Two
    /// equal fingerprints mean nothing a reload would pick up has changed
    /// (files edited inside an already-scanned folder are covered by the
    /// caller reloading on save).
    pub fn fingerprint(&self) -> Vec<Option<SystemTime>> {
        fingerprint_of(&self.watched)
    }
}

/// Modification times for `paths` (missing files read as `None`).
pub fn fingerprint_of(paths: &[PathBuf]) -> Vec<Option<SystemTime>> {
    paths
        .iter()
        .map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
        .collect()
}

fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Read the profile's target from the first `profiles.yml` that defines
/// `profile`: the project root, then each of `options.profiles_dirs`.
fn read_target(
    root: &Path,
    profile: &str,
    options: &LoadOptions,
    watched: &mut Vec<PathBuf>,
) -> DbtTarget {
    let candidates =
        std::iter::once(root.to_path_buf()).chain(options.profiles_dirs.iter().cloned());
    for dir in candidates {
        let path = dir.join("profiles.yml");
        watched.push(path.clone());
        let Ok(Some(doc)) = load_yaml(&path) else {
            continue;
        };
        let Some(profile_doc) = get(&doc, profile) else {
            continue;
        };
        let render = |value: Option<String>| -> Option<String> {
            let value = value?;
            Some(render_text_with_env(&value, options).unwrap_or(value))
        };
        let target_name = render(get_str(profile_doc, "target"));
        let output = target_name
            .as_deref()
            .and_then(|t| get(profile_doc, "outputs").and_then(|o| get(o, t)));
        let Some(output) = output else {
            return DbtTarget {
                name: target_name,
                profile_name: Some(profile.to_string()),
                ..DbtTarget::default()
            };
        };
        return DbtTarget {
            name: target_name,
            schema: render(get_str(output, "schema").or_else(|| get_str(output, "dataset"))),
            database: render(
                get_str(output, "database")
                    .or_else(|| get_str(output, "dbname"))
                    .or_else(|| get_str(output, "project")),
            ),
            adapter: render(get_str(output, "type")),
            profile_name: Some(profile.to_string()),
        };
    }
    DbtTarget {
        profile_name: Some(profile.to_string()),
        ..DbtTarget::default()
    }
}
