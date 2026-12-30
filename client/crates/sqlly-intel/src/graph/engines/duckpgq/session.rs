//! Detecting DuckPGQ and switching it on for a session.
//!
//! A DuckDB session speaks graph SQL only after `LOAD duckpgq` and, on
//! DuckDB 2.0 and later, after `duckpgq` is in the session's
//! `active_grammar_extensions` (a LOCAL setting, so every connection needs
//! it). [`plan_session_setup`] decides, from one probe row and the script
//! about to run, which setup statements to run first and which hint to add
//! if the script still fails to parse.

use crate::graph::catalog::{CatalogQuery, CatalogResult, GraphCatalogError, result_by_id};
use sqlly_lang::graph::dialect::parse_major_version;
use sqlly_lang::graph::{GraphEngineProfile, GraphProbe, resolve_graph_profile};
use sqlly_lang::sqlmodel::DatabaseType;

pub const EXTENSION: &str = "duckpgq";
pub const PROBE_ID: &str = "duckdb.probe";

/// The DuckPGQ catalog table (one row per element table of every graph).
pub const GRAPH_CATALOG_TABLE: &str = "__duckpgq_internal";

pub const INSTALL_SQL: &str = "INSTALL duckpgq FROM community";
pub const LOAD_SQL: &str = "LOAD duckpgq";

/// Adds `duckpgq` to the session's grammar extensions, keeping any others.
pub const ACTIVATE_GRAMMAR_SQL: &str = "SET active_grammar_extensions = \
     list_distinct(list_append(current_setting('active_grammar_extensions'), 'duckpgq'))";

/// One row: version, loaded extensions, whether duckpgq is installed and
/// loaded, and whether the current database holds DuckPGQ graphs.
pub fn probe_query() -> CatalogQuery {
    CatalogQuery::new(
        PROBE_ID,
        "SELECT version() AS server_version, \
         (SELECT string_agg(extension_name, ',') FROM duckdb_extensions() WHERE loaded) AS extensions, \
         (SELECT coalesce(bool_or(installed), false) FROM duckdb_extensions() WHERE extension_name = 'duckpgq') AS duckpgq_installed, \
         (SELECT coalesce(bool_or(loaded), false) FROM duckdb_extensions() WHERE extension_name = 'duckpgq') AS duckpgq_loaded, \
         EXISTS (SELECT 1 FROM duckdb_tables() WHERE table_name = '__duckpgq_internal' AND database_name = current_database()) AS has_graph_catalog",
    )
}

/// The same where DuckDB can't list its extensions: with files closed it may not
/// look into the folder they are in. Loaded is then what has functions here, and
/// what is only installed stays unknown.
pub fn probe_query_without_list() -> CatalogQuery {
    CatalogQuery::new(
        PROBE_ID,
        "SELECT version() AS server_version, NULL AS extensions, false AS duckpgq_installed, \
         EXISTS (SELECT 1 FROM duckdb_functions() WHERE function_name IN ('pagerank', 'iterativelength', 'shortestpath')) AS duckpgq_loaded, \
         EXISTS (SELECT 1 FROM duckdb_tables() WHERE table_name = '__duckpgq_internal' AND database_name = current_database()) AS has_graph_catalog",
    )
}

/// What the probe found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DuckPgqProbe {
    pub server_version: Option<String>,
    /// Major version (`v2.0.1` → 2).
    pub major: Option<u32>,
    /// Loaded extensions.
    pub extensions: Vec<String>,
    pub installed: bool,
    pub loaded: bool,
    /// `__duckpgq_internal` exists in the current database.
    pub has_graph_catalog: bool,
}

impl DuckPgqProbe {
    /// DuckDB 2.0 replaced parser extensions with grammar extensions that a
    /// session must activate by name.
    pub fn needs_grammar_activation(&self) -> bool {
        self.major.is_some_and(|m| m >= 2)
    }

    /// The graph profile for this connection. `loading_allowed` is false in
    /// builds that may not load extension code (the Mac App Store edition,
    /// proxy engines): there an installed-but-unloaded DuckPGQ is unusable.
    pub fn profile(&self, loading_allowed: bool) -> GraphEngineProfile {
        let mut extensions: Vec<&str> = self.extensions.iter().map(String::as_str).collect();
        if self.loaded || (self.installed && loading_allowed) {
            extensions.push(EXTENSION);
        }
        resolve_graph_profile(
            DatabaseType::DuckDb,
            &GraphProbe {
                server_version: self.server_version.as_deref(),
                extensions: &extensions,
            },
        )
    }
}

pub fn parse_probe(results: &[CatalogResult<'_>]) -> Result<DuckPgqProbe, GraphCatalogError> {
    let r = result_by_id(results, PROBE_ID)
        .ok_or_else(|| GraphCatalogError::MissingResult(PROBE_ID.to_string()))?;
    let row = r
        .rows
        .first()
        .ok_or_else(|| GraphCatalogError::Malformed("probe returned no row".to_string()))?;
    let server_version = r.text(row, "server_version");
    Ok(DuckPgqProbe {
        major: server_version.as_deref().and_then(parse_major_version),
        server_version,
        extensions: r
            .text(row, "extensions")
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        installed: r.flag(row, "duckpgq_installed"),
        loaded: r.flag(row, "duckpgq_loaded"),
        has_graph_catalog: r.flag(row, "has_graph_catalog"),
    })
}

/// How a script relates to DuckPGQ, from a cheap scan of its words (outside
/// strings and comments).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScriptGraphUse {
    /// `CREATE`/`DROP`/`DESCRIBE PROPERTY GRAPH`, `GRAPH_TABLE`/`GRAPH TABLE`
    /// or one of DuckPGQ's graph table functions.
    pub uses_graph_syntax: bool,
    /// `INSTALL duckpgq` (with or without `FROM community`, `FORCE`).
    pub installs: bool,
    /// `LOAD duckpgq`.
    pub loads: bool,
}

impl ScriptGraphUse {
    pub fn any(&self) -> bool {
        self.uses_graph_syntax || self.installs || self.loads
    }
}

const GRAPH_FUNCTIONS: &[&str] = &[
    "pagerank",
    "weakly_connected_component",
    "local_clustering_coefficient",
    "summarize_property_graph",
];

/// Scan `sql` for DuckPGQ use. Allocation-light: one pass collecting code
/// words; most scripts bail on the first byte check.
pub fn scan_script(sql: &str) -> ScriptGraphUse {
    let mut out = ScriptGraphUse::default();
    // Fast path: every trigger word contains "graph", "duckpgq", "pagerank",
    // "component" or "coefficient".
    let lower = sql.to_ascii_lowercase();
    if !["graph", "duckpgq", "pagerank", "component", "coefficient"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return out;
    }
    let words = super::check::code_words(sql);
    let w = |i: usize| words.get(i).map(|t| t.text.as_str()).unwrap_or("");
    for i in 0..words.len() {
        let word = w(i);
        match word {
            "graph_table" => out.uses_graph_syntax = true,
            "graph" if w(i + 1) == "table" => out.uses_graph_syntax = true,
            "property" if w(i + 1) == "graph" => {
                let prev = w(i.wrapping_sub(1));
                let prev2 = w(i.wrapping_sub(2));
                if matches!(prev, "create" | "drop" | "describe" | "replace" | "alter")
                    || prev2 == "create"
                {
                    out.uses_graph_syntax = true;
                }
            }
            "install" if w(i + 1) == EXTENSION => out.installs = true,
            "load" if w(i + 1) == EXTENSION => out.loads = true,
            f if GRAPH_FUNCTIONS.contains(&f)
                && words.get(i + 1).is_some_and(|t| t.text == "(") =>
            {
                out.uses_graph_syntax = true
            }
            _ => {}
        }
    }
    out
}

/// Why graph SQL may still fail after setup, so the error can say how to
/// fix it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupHint {
    /// DuckPGQ is not installed: `INSTALL duckpgq FROM community`.
    NotInstalled,
    /// This build may not load extensions (Mac App Store edition, proxy).
    LoadingNotAllowed,
}

impl SetupHint {
    /// Translation key (the `services.*` keys are resolved by the app).
    pub fn key(self) -> &'static str {
        match self {
            SetupHint::NotInstalled => "services.duckdb.graph.not_installed",
            SetupHint::LoadingNotAllowed => "services.duckdb.graph.loading_not_allowed",
        }
    }

    pub fn english(self) -> &'static str {
        match self {
            SetupHint::NotInstalled => {
                "Property graph SQL needs the DuckPGQ extension, which isn't installed in this DuckDB. Run INSTALL duckpgq FROM community; once, then run your query again."
            }
            SetupHint::LoadingNotAllowed => {
                "Property graph SQL needs the DuckPGQ extension, and this edition of SQLLY can't load DuckDB extensions."
            }
        }
    }
}

/// Statements to run before a script, plus a hint for parse failures.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetupPlan {
    pub statements: Vec<&'static str>,
    pub hint: Option<SetupHint>,
}

/// Decide setup for a script. `loading_allowed` mirrors the engine's
/// extension policy. Never installs unless the script itself asks to.
pub fn plan_session_setup(
    usage: ScriptGraphUse,
    probe: &DuckPgqProbe,
    loading_allowed: bool,
) -> SetupPlan {
    let mut plan = SetupPlan::default();
    if !usage.any() {
        return plan;
    }
    if !loading_allowed {
        if !probe.loaded && usage.uses_graph_syntax {
            plan.hint = Some(SetupHint::LoadingNotAllowed);
        }
        if probe.loaded && probe.needs_grammar_activation() {
            plan.statements.push(ACTIVATE_GRAMMAR_SQL);
        }
        return plan;
    }
    let will_be_installed = probe.installed || usage.installs;
    if !probe.installed && usage.installs {
        plan.statements.push(INSTALL_SQL);
    }
    let will_be_loaded = probe.loaded || will_be_installed;
    if !probe.loaded && will_be_installed {
        plan.statements.push(LOAD_SQL);
    }
    if will_be_loaded && probe.needs_grammar_activation() {
        plan.statements.push(ACTIVATE_GRAMMAR_SQL);
    }
    if !will_be_loaded && usage.uses_graph_syntax {
        plan.hint = Some(SetupHint::NotInstalled);
    }
    plan
}

/// Whether a DuckDB error message is a parse/bind failure that a missing or
/// inactive DuckPGQ (or an unsupported DuckPGQ form) would explain.
pub fn is_graph_parse_failure(message: &str) -> bool {
    let m = message.trim_start();
    [
        "Parser Error",
        "Binder Error",
        "Catalog Error",
        "Not implemented Error",
    ]
    .iter()
    .any(|p| m.starts_with(p) || m.contains(&format!(": {p}")))
}
