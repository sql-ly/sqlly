//! Spark Environment & Library Drift Auditor.
//!
//! Parses Microsoft Fabric Environment definitions (`Sparkcompute.yml`,
//! `Libraries/PublicLibraries/environment.yml`, and
//! `Libraries/CustomLibraries/*.whl`) into [`SparkEnvironmentSpec`]s, checks
//! Fabric Spark runtime lifecycles (flagging deprecated runtimes `1.1` / Spark
//! 3.3 and `1.2` / Spark 3.4 with upgrade target `1.3` / Spark 3.5), and diffs
//! runtimes, PyPI/Conda packages, custom wheels, and Spark properties across
//! Dev/Test/Prod stages.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::definition::DecodedDefinition;

/// Parsed specification of a Fabric Spark Environment in a workspace/stage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparkEnvironmentSpec {
    pub workspace: String,
    pub env_name: String,
    pub stage: String,
    pub runtime_version: Option<String>,
    pub spark_properties: BTreeMap<String, String>,
    pub pypi_packages: BTreeMap<String, String>,
    pub conda_packages: BTreeMap<String, String>,
    pub custom_wheels: Vec<String>,
}

/// Notebook runtime pin metadata audited alongside Spark Environments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookRuntimePin {
    pub workspace: String,
    pub notebook_name: String,
    pub attached_environment: Option<String>,
    pub runtime_version: String,
}

/// Lifecycle support status of a Fabric Spark runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RuntimeSupportStatus {
    Supported,
    Deprecated,
    EndOfSupport,
    Unknown,
}

impl RuntimeSupportStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Supported => "Supported",
            Self::Deprecated => "Deprecated",
            Self::EndOfSupport => "End of Support",
            Self::Unknown => "Unknown",
        }
    }

    pub fn needs_upgrade(self) -> bool {
        matches!(self, Self::Deprecated | Self::EndOfSupport)
    }
}

/// Classification of a Fabric Spark runtime version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeLifecycle {
    pub runtime_version: String,
    pub spark_version: String,
    pub status: RuntimeSupportStatus,
    pub upgrade_target: Option<String>,
    pub note: String,
}

/// Classifies a Fabric Spark runtime string (`"1.1"`, `"1.2"`, `"1.3"`,
/// `"Spark 3.3"`, etc.) against known Fabric runtime lifecycles.
pub fn classify_fabric_runtime(runtime_version: &str) -> RuntimeLifecycle {
    let norm = runtime_version.trim().to_ascii_lowercase();
    if norm == "1.1"
        || norm.starts_with("1.1.")
        || norm.contains("runtime 1.1")
        || norm.contains("spark 3.3")
        || norm == "3.3"
    {
        RuntimeLifecycle {
            runtime_version: runtime_version.trim().to_string(),
            spark_version: "Spark 3.3".to_string(),
            status: RuntimeSupportStatus::EndOfSupport,
            upgrade_target: Some("1.3 (Spark 3.5)".to_string()),
            note: "Fabric Runtime 1.1 (Spark 3.3) is end-of-support; upgrade to Runtime 1.3 (Spark 3.5)."
                .to_string(),
        }
    } else if norm == "1.2"
        || norm.starts_with("1.2.")
        || norm.contains("runtime 1.2")
        || norm.contains("spark 3.4")
        || norm == "3.4"
    {
        RuntimeLifecycle {
            runtime_version: runtime_version.trim().to_string(),
            spark_version: "Spark 3.4".to_string(),
            status: RuntimeSupportStatus::Deprecated,
            upgrade_target: Some("1.3 (Spark 3.5)".to_string()),
            note: "Fabric Runtime 1.2 (Spark 3.4) is deprecated; plan migration to Runtime 1.3 (Spark 3.5)."
                .to_string(),
        }
    } else if norm == "1.3"
        || norm.starts_with("1.3.")
        || norm.contains("runtime 1.3")
        || norm.contains("spark 3.5")
        || norm == "3.5"
    {
        RuntimeLifecycle {
            runtime_version: runtime_version.trim().to_string(),
            spark_version: "Spark 3.5".to_string(),
            status: RuntimeSupportStatus::Supported,
            upgrade_target: None,
            note: "Fabric Runtime 1.3 (Spark 3.5) is the current supported runtime.".to_string(),
        }
    } else {
        RuntimeLifecycle {
            runtime_version: runtime_version.trim().to_string(),
            spark_version: "Unknown".to_string(),
            status: RuntimeSupportStatus::Unknown,
            upgrade_target: None,
            note: format!(
                "Unrecognized Fabric Spark runtime `{}`.",
                runtime_version.trim()
            ),
        }
    }
}

/// Parses a Fabric Environment's [`DecodedDefinition`] into a [`SparkEnvironmentSpec`].
pub fn parse_spark_environment(
    workspace: &str,
    env_name: &str,
    stage: &str,
    def: &DecodedDefinition,
) -> SparkEnvironmentSpec {
    let mut runtime_version: Option<String> = None;
    let mut spark_properties: BTreeMap<String, String> = BTreeMap::new();
    let mut pypi_packages: BTreeMap<String, String> = BTreeMap::new();
    let mut conda_packages: BTreeMap<String, String> = BTreeMap::new();
    let mut custom_wheels: BTreeSet<String> = BTreeSet::new();

    for part in &def.parts {
        let lower_path = part.path.to_ascii_lowercase();
        let file_name = lower_path.rsplit('/').next().unwrap_or(lower_path.as_str());

        if matches!(
            file_name,
            "sparkcompute.yml" | "sparkcompute.yaml" | "sparkcompute.json"
        ) {
            if let Some(text) = part.text.as_deref() {
                let (rt, props) = parse_spark_compute(text);
                if rt.is_some() {
                    runtime_version = rt;
                }
                spark_properties.extend(props);
            }
        } else if matches!(file_name, "environment.yml" | "environment.yaml")
            || lower_path.contains("publiclibraries/") && file_name.ends_with(".yml")
        {
            if let Some(text) = part.text.as_deref() {
                let (conda, pypi) = parse_environment_yml(text);
                conda_packages.extend(conda);
                pypi_packages.extend(pypi);
            }
        } else if lower_path.ends_with(".whl")
            && let Some(raw_name) = part.path.rsplit('/').next()
        {
            custom_wheels.insert(raw_name.to_string());
        }
    }

    SparkEnvironmentSpec {
        workspace: workspace.to_string(),
        env_name: env_name.to_string(),
        stage: stage.to_string(),
        runtime_version,
        spark_properties,
        pypi_packages,
        conda_packages,
        custom_wheels: custom_wheels.into_iter().collect(),
    }
}

/// Parses `Sparkcompute.yml` (or JSON fallback) for `runtime_version` and
/// `spark_conf` / `spark_properties` / `sparkProperties`.
fn parse_spark_compute(text: &str) -> (Option<String>, BTreeMap<String, String>) {
    let normalized = text.replace("\r\n", "\n");
    let trimmed = normalized.trim_start_matches('\u{feff}').trim();

    if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        let rt = val
            .get("runtimeVersion")
            .or_else(|| val.get("runtime_version"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut props = BTreeMap::new();
        if let Some(obj) = val
            .get("sparkProperties")
            .or_else(|| val.get("spark_conf"))
            .or_else(|| val.get("spark_properties"))
            .and_then(Value::as_object)
        {
            for (k, v) in obj {
                let s = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                props.insert(k.clone(), s);
            }
        }
        return (rt, props);
    }

    let mut runtime_version: Option<String> = None;
    let mut props: BTreeMap<String, String> = BTreeMap::new();
    let mut in_spark_conf = false;
    let mut conf_indent: usize = 0;

    for raw_line in normalized.lines() {
        let line = strip_yaml_comment(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();

        if in_spark_conf {
            if indent > conf_indent {
                if let Some((k, v)) = split_yaml_kv(trimmed) {
                    props.insert(unquote_yaml(k), unquote_yaml(v));
                }
                continue;
            } else {
                in_spark_conf = false;
            }
        }

        if let Some((k, v)) = split_yaml_kv(trimmed) {
            let key_lower = k.trim().to_ascii_lowercase();
            match key_lower.as_str() {
                "runtime_version"
                | "runtimeversion"
                | "spark_runtime_version"
                | "sparkruntimeversion" => {
                    let val = unquote_yaml(v);
                    if !val.is_empty() {
                        runtime_version = Some(val);
                    }
                }
                "spark_conf" | "spark_properties" | "sparkproperties" => {
                    in_spark_conf = true;
                    conf_indent = indent;
                }
                _ => {}
            }
        }
    }

    (runtime_version, props)
}

/// Parses a Conda/Fabric `environment.yml` file into `(conda_packages, pypi_packages)`.
fn parse_environment_yml(text: &str) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let normalized = text.replace("\r\n", "\n");
    let mut conda: BTreeMap<String, String> = BTreeMap::new();
    let mut pypi: BTreeMap<String, String> = BTreeMap::new();

    let mut in_deps = false;
    let mut deps_indent: usize = 0;
    let mut in_pip = false;
    let mut pip_indent: usize = 0;

    for raw_line in normalized.lines() {
        let line = strip_yaml_comment(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();

        if !in_deps {
            if let Some((k, _)) = split_yaml_kv(trimmed)
                && k.trim().eq_ignore_ascii_case("dependencies")
            {
                in_deps = true;
                deps_indent = indent;
            }
            continue;
        }

        if indent <= deps_indent && !trimmed.starts_with('-') {
            in_deps = false;
            in_pip = false;
            continue;
        }

        if in_pip && indent <= pip_indent {
            in_pip = false;
        }

        if let Some(rest) = trimmed.strip_prefix('-') {
            let item = unquote_yaml(rest.trim());
            if item.is_empty() {
                continue;
            }
            if item.eq_ignore_ascii_case("pip:") {
                in_pip = true;
                pip_indent = indent;
                continue;
            }
            if in_pip {
                let (name, ver) = split_package_spec(&item);
                if !name.is_empty() {
                    pypi.insert(name, ver);
                }
            } else {
                // Skip bare `pip` / `pip=...` meta-entry if followed by `pip:`
                let (name, ver) = split_package_spec(&item);
                if !name.is_empty() {
                    conda.insert(name, ver);
                }
            }
        }
    }

    (conda, pypi)
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_yaml_kv(trimmed: &str) -> Option<(&str, &str)> {
    let idx = trimmed.find(':')?;
    let key = trimmed[..idx].trim();
    let val = trimmed[idx + 1..].trim();
    if key.is_empty() {
        None
    } else {
        Some((key, val))
    }
}

fn unquote_yaml(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn split_package_spec(spec: &str) -> (String, String) {
    let spec = spec.trim();
    // Handle `pkg==1.2.3`, `pkg>=1.0,<2.0`, `pkg=1.2`, `pkg~=1.2`, `pkg!=1.0`.
    let ops = ["==", ">=", "<=", "~=", "!=", ">", "<", "="];
    let mut earliest: Option<(usize, &str)> = None;
    for op in ops {
        if let Some(pos) = spec.find(op)
            && earliest.is_none_or(|(best, _)| pos < best)
        {
            earliest = Some((pos, op));
        }
    }
    match earliest {
        Some((pos, _)) => {
            let name = spec[..pos].trim().to_ascii_lowercase();
            let ver = spec[pos..].trim().trim_start_matches('=').to_string();
            let ver = if ver.is_empty() { "*".to_string() } else { ver };
            (name, ver)
        }
        None => (spec.to_ascii_lowercase(), "*".to_string()),
    }
}

/// Kind of environment drift detected across stages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DriftCategory {
    RuntimeVersion,
    PypiPackage,
    CondaPackage,
    CustomWheel,
    SparkProperty,
}

impl DriftCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::RuntimeVersion => "Runtime Version",
            Self::PypiPackage => "PyPI Package",
            Self::CondaPackage => "Conda Package",
            Self::CustomWheel => "Custom Wheel",
            Self::SparkProperty => "Spark Property",
        }
    }
}

/// Severity of an environment drift entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DriftSeverity {
    Info,
    Warning,
    Critical,
}

impl DriftSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Warning => "Warning",
            Self::Critical => "Critical",
        }
    }
}

/// One detected difference across stages for a Spark Environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvDriftEntry {
    pub env_name: String,
    pub category: DriftCategory,
    pub severity: DriftSeverity,
    pub key: String,
    /// Stage -> observed value (`None` when absent in that stage).
    pub values_by_stage: BTreeMap<String, Option<String>>,
    pub summary: String,
}

/// A Spark Environment pinned to a deprecated or end-of-support runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeprecatedEnvironmentRuntime {
    pub workspace: String,
    pub env_name: String,
    pub stage: String,
    pub runtime_version: String,
    pub spark_version: String,
    pub status: RuntimeSupportStatus,
    pub upgrade_target: String,
}

/// A Notebook pinned to a deprecated or end-of-support Fabric Spark runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeprecatedNotebookPin {
    pub workspace: String,
    pub notebook_name: String,
    pub attached_environment: Option<String>,
    pub runtime_version: String,
    pub spark_version: String,
    pub status: RuntimeSupportStatus,
    pub upgrade_target: String,
    pub recommendation: String,
}

/// Full Spark Environment & Notebook runtime drift audit report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvDriftReport {
    pub stages: Vec<String>,
    pub environments_audited: usize,
    pub notebooks_audited: usize,
    pub drift_entries: Vec<EnvDriftEntry>,
    pub deprecated_environments: Vec<DeprecatedEnvironmentRuntime>,
    pub deprecated_notebooks: Vec<DeprecatedNotebookPin>,
}

/// Audits Spark Environments across stages for runtime, PyPI/Conda package,
/// custom `.whl`, and Spark property drift, and flags deprecated runtime pins
/// on both environments and notebooks.
pub fn audit_environment_drift(
    envs: &[SparkEnvironmentSpec],
    notebooks: &[NotebookRuntimePin],
) -> EnvDriftReport {
    let stages = ordered_stages(envs.iter().map(|e| e.stage.as_str()));

    let mut deprecated_environments: Vec<DeprecatedEnvironmentRuntime> = Vec::new();
    for env in envs {
        if let Some(rt) = env.runtime_version.as_deref() {
            let lc = classify_fabric_runtime(rt);
            if lc.status.needs_upgrade() {
                deprecated_environments.push(DeprecatedEnvironmentRuntime {
                    workspace: env.workspace.clone(),
                    env_name: env.env_name.clone(),
                    stage: env.stage.clone(),
                    runtime_version: lc.runtime_version,
                    spark_version: lc.spark_version,
                    status: lc.status,
                    upgrade_target: lc
                        .upgrade_target
                        .unwrap_or_else(|| "1.3 (Spark 3.5)".to_string()),
                });
            }
        }
    }

    let mut deprecated_notebooks: Vec<DeprecatedNotebookPin> = Vec::new();
    for nb in notebooks {
        let lc = classify_fabric_runtime(&nb.runtime_version);
        if lc.status.needs_upgrade() {
            let target = lc
                .upgrade_target
                .unwrap_or_else(|| "1.3 (Spark 3.5)".to_string());
            deprecated_notebooks.push(DeprecatedNotebookPin {
                workspace: nb.workspace.clone(),
                notebook_name: nb.notebook_name.clone(),
                attached_environment: nb.attached_environment.clone(),
                runtime_version: lc.runtime_version,
                spark_version: lc.spark_version,
                status: lc.status,
                upgrade_target: target.clone(),
                recommendation: format!(
                    "Upgrade notebook `{}` from {} to {}.",
                    nb.notebook_name, nb.runtime_version, target
                ),
            });
        }
    }
    deprecated_notebooks.sort_by(|a, b| {
        b.status
            .cmp(&a.status)
            .then_with(|| a.workspace.cmp(&b.workspace))
            .then_with(|| a.notebook_name.cmp(&b.notebook_name))
    });

    // Group environments by env_name and diff across stages.
    let mut by_name: BTreeMap<&str, BTreeMap<&str, &SparkEnvironmentSpec>> = BTreeMap::new();
    for env in envs {
        by_name
            .entry(env.env_name.as_str())
            .or_default()
            .insert(env.stage.as_str(), env);
    }

    let mut drift_entries: Vec<EnvDriftEntry> = Vec::new();

    for (env_name, stage_map) in by_name {
        if stage_map.len() < 2 {
            continue;
        }
        let env_stages: Vec<String> = stages
            .iter()
            .filter(|s| stage_map.contains_key(s.as_str()))
            .cloned()
            .collect();

        // 1. Runtime version drift.
        let rt_vals: BTreeMap<String, Option<String>> = env_stages
            .iter()
            .map(|s| (s.clone(), stage_map[s.as_str()].runtime_version.clone()))
            .collect();
        if has_distinct_values(&rt_vals) {
            drift_entries.push(EnvDriftEntry {
                env_name: env_name.to_string(),
                category: DriftCategory::RuntimeVersion,
                severity: DriftSeverity::Critical,
                key: "runtime_version".to_string(),
                summary: format!(
                    "Runtime version differs across stages: {}",
                    format_stage_map(&env_stages, &rt_vals)
                ),
                values_by_stage: rt_vals,
            });
        }

        // 2. PyPI packages.
        let pypi_keys: BTreeSet<&str> = stage_map
            .values()
            .flat_map(|e| e.pypi_packages.keys().map(String::as_str))
            .collect();
        for pkg in pypi_keys {
            let vals: BTreeMap<String, Option<String>> = env_stages
                .iter()
                .map(|s| {
                    (
                        s.clone(),
                        stage_map[s.as_str()].pypi_packages.get(pkg).cloned(),
                    )
                })
                .collect();
            if has_distinct_values(&vals) {
                let missing_any = vals.values().any(Option::is_none);
                drift_entries.push(EnvDriftEntry {
                    env_name: env_name.to_string(),
                    category: DriftCategory::PypiPackage,
                    severity: if missing_any {
                        DriftSeverity::Critical
                    } else {
                        DriftSeverity::Warning
                    },
                    key: pkg.to_string(),
                    summary: format!(
                        "PyPI package `{pkg}` differs: {}",
                        format_stage_map(&env_stages, &vals)
                    ),
                    values_by_stage: vals,
                });
            }
        }

        // 3. Conda packages.
        let conda_keys: BTreeSet<&str> = stage_map
            .values()
            .flat_map(|e| e.conda_packages.keys().map(String::as_str))
            .collect();
        for pkg in conda_keys {
            let vals: BTreeMap<String, Option<String>> = env_stages
                .iter()
                .map(|s| {
                    (
                        s.clone(),
                        stage_map[s.as_str()].conda_packages.get(pkg).cloned(),
                    )
                })
                .collect();
            if has_distinct_values(&vals) {
                let missing_any = vals.values().any(Option::is_none);
                drift_entries.push(EnvDriftEntry {
                    env_name: env_name.to_string(),
                    category: DriftCategory::CondaPackage,
                    severity: if missing_any {
                        DriftSeverity::Critical
                    } else {
                        DriftSeverity::Warning
                    },
                    key: pkg.to_string(),
                    summary: format!(
                        "Conda package `{pkg}` differs: {}",
                        format_stage_map(&env_stages, &vals)
                    ),
                    values_by_stage: vals,
                });
            }
        }

        // 4. Custom wheels (grouped by package stem, e.g. `acme_utils` from `acme_utils-1.2.0-py3-none-any.whl`).
        let mut wheel_stems: BTreeSet<String> = BTreeSet::new();
        let mut wheels_by_stage: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
        for (&stage, env) in &stage_map {
            let entry = wheels_by_stage.entry(stage).or_default();
            for whl in &env.custom_wheels {
                let stem = wheel_package_stem(whl);
                wheel_stems.insert(stem.clone());
                entry.insert(stem, whl.clone());
            }
        }
        for stem in wheel_stems {
            let vals: BTreeMap<String, Option<String>> = env_stages
                .iter()
                .map(|s| {
                    let v = wheels_by_stage
                        .get(s.as_str())
                        .and_then(|m| m.get(&stem))
                        .cloned();
                    (s.clone(), v)
                })
                .collect();
            if has_distinct_values(&vals) {
                drift_entries.push(EnvDriftEntry {
                    env_name: env_name.to_string(),
                    category: DriftCategory::CustomWheel,
                    severity: DriftSeverity::Critical,
                    key: stem.clone(),
                    summary: format!(
                        "Custom wheel `{stem}` differs: {}",
                        format_stage_map(&env_stages, &vals)
                    ),
                    values_by_stage: vals,
                });
            }
        }

        // 5. Spark properties.
        let prop_keys: BTreeSet<&str> = stage_map
            .values()
            .flat_map(|e| e.spark_properties.keys().map(String::as_str))
            .collect();
        for prop in prop_keys {
            let vals: BTreeMap<String, Option<String>> = env_stages
                .iter()
                .map(|s| {
                    (
                        s.clone(),
                        stage_map[s.as_str()].spark_properties.get(prop).cloned(),
                    )
                })
                .collect();
            if has_distinct_values(&vals) {
                drift_entries.push(EnvDriftEntry {
                    env_name: env_name.to_string(),
                    category: DriftCategory::SparkProperty,
                    severity: DriftSeverity::Warning,
                    key: prop.to_string(),
                    summary: format!(
                        "Spark property `{prop}` differs: {}",
                        format_stage_map(&env_stages, &vals)
                    ),
                    values_by_stage: vals,
                });
            }
        }
    }

    drift_entries.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.env_name.cmp(&b.env_name))
            .then_with(|| a.category.cmp(&b.category))
            .then_with(|| a.key.cmp(&b.key))
    });

    EnvDriftReport {
        stages,
        environments_audited: envs.len(),
        notebooks_audited: notebooks.len(),
        drift_entries,
        deprecated_environments,
        deprecated_notebooks,
    }
}

fn wheel_package_stem(filename: &str) -> String {
    let base = filename.strip_suffix(".whl").unwrap_or(filename);
    base.split('-').next().unwrap_or(base).to_ascii_lowercase()
}

fn has_distinct_values(vals: &BTreeMap<String, Option<String>>) -> bool {
    let mut iter = vals.values();
    let Some(first) = iter.next() else {
        return false;
    };
    iter.any(|v| v != first)
}

fn format_stage_map(stages: &[String], vals: &BTreeMap<String, Option<String>>) -> String {
    stages
        .iter()
        .map(|s| {
            let v = vals
                .get(s)
                .and_then(|o| o.as_deref())
                .unwrap_or("(missing)");
            format!("{s}={v}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn ordered_stages<'a>(iter: impl Iterator<Item = &'a str>) -> Vec<String> {
    let unique: BTreeSet<String> = iter.map(str::to_string).collect();
    let mut out: Vec<String> = unique.into_iter().collect();
    out.sort_by(|a, b| stage_rank(a).cmp(&stage_rank(b)).then_with(|| a.cmp(b)));
    out
}

fn stage_rank(stage: &str) -> u8 {
    match stage.to_ascii_lowercase().as_str() {
        "dev" | "development" => 0,
        "test" | "qa" | "uat" | "staging" => 1,
        "prod" | "production" | "prd" => 2,
        _ => 3,
    }
}

/// Exports an [`EnvDriftReport`] as pretty-printed JSON.
pub fn env_drift_to_json(report: &EnvDriftReport) -> String {
    serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_string())
}

/// Exports an [`EnvDriftReport`] as a Markdown report.
pub fn env_drift_to_markdown(report: &EnvDriftReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Spark Environment & Library Drift Audit\n");
    let _ = writeln!(
        out,
        "- **Stages**: {}",
        if report.stages.is_empty() {
            "(none)".to_string()
        } else {
            report.stages.join(", ")
        }
    );
    let _ = writeln!(
        out,
        "- **Environments audited**: {}",
        report.environments_audited
    );
    let _ = writeln!(out, "- **Notebooks audited**: {}", report.notebooks_audited);
    let _ = writeln!(out, "- **Drift entries**: {}", report.drift_entries.len());
    let _ = writeln!(
        out,
        "- **Deprecated notebook pins**: {}\n",
        report.deprecated_notebooks.len()
    );

    if !report.drift_entries.is_empty() {
        let _ = writeln!(out, "## Cross-Stage Drift\n");
        let mut header = String::from("| Severity | Environment | Category | Key |");
        let mut sep = String::from("| --- | --- | --- | --- |");
        for stage in &report.stages {
            let _ = write!(header, " {} |", escape_md(stage));
            sep.push_str(" --- |");
        }
        let _ = writeln!(out, "{header}");
        let _ = writeln!(out, "{sep}");
        for entry in &report.drift_entries {
            let _ = write!(
                out,
                "| {} | {} | {} | {} |",
                entry.severity.label(),
                escape_md(&entry.env_name),
                entry.category.label(),
                escape_md(&entry.key)
            );
            for stage in &report.stages {
                let val = entry
                    .values_by_stage
                    .get(stage)
                    .and_then(|v| v.as_deref())
                    .unwrap_or("_(missing)_");
                let _ = write!(out, " {} |", escape_md(val));
            }
            out.push('\n');
        }
    }

    if !report.deprecated_notebooks.is_empty() {
        let _ = writeln!(out, "\n## Deprecated Notebook Runtime Pins\n");
        let _ = writeln!(
            out,
            "| Workspace | Notebook | Environment | Current Runtime | Status | Upgrade Target |"
        );
        let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- |");
        for nb in &report.deprecated_notebooks {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} ({}) | {} | {} |",
                escape_md(&nb.workspace),
                escape_md(&nb.notebook_name),
                escape_md(nb.attached_environment.as_deref().unwrap_or("-")),
                escape_md(&nb.runtime_version),
                escape_md(&nb.spark_version),
                nb.status.label(),
                escape_md(&nb.upgrade_target)
            );
        }
    }

    out
}

/// Exports an [`EnvDriftReport`] as RFC 4180 CSV with LF line endings.
pub fn env_drift_to_csv(report: &EnvDriftReport) -> String {
    let mut out = String::new();
    let mut header = vec![
        "record_type".to_string(),
        "severity".to_string(),
        "environment_or_workspace".to_string(),
        "category".to_string(),
        "key_or_notebook".to_string(),
    ];
    header.extend(report.stages.iter().map(|s| format!("stage_{s}")));
    header.push("summary".to_string());
    out.push_str(&header.join(","));
    out.push('\n');

    for entry in &report.drift_entries {
        let mut row = vec![
            "drift".to_string(),
            entry.severity.label().to_string(),
            csv_escape(&entry.env_name),
            csv_escape(entry.category.label()),
            csv_escape(&entry.key),
        ];
        for stage in &report.stages {
            let val = entry
                .values_by_stage
                .get(stage)
                .and_then(|v| v.as_deref())
                .unwrap_or("");
            row.push(csv_escape(val));
        }
        row.push(csv_escape(&entry.summary));
        out.push_str(&row.join(","));
        out.push('\n');
    }

    for nb in &report.deprecated_notebooks {
        let mut row = vec![
            "deprecated_notebook".to_string(),
            nb.status.label().to_string(),
            csv_escape(&nb.workspace),
            "NotebookRuntimePin".to_string(),
            csv_escape(&nb.notebook_name),
        ];
        for _ in &report.stages {
            row.push(String::new());
        }
        row.push(csv_escape(&nb.recommendation));
        out.push_str(&row.join(","));
        out.push('\n');
    }

    out
}

/// Returns a synthetic [`EnvDriftReport`] demonstrating runtime, library, wheel,
/// Spark conf drift, and deprecated notebook runtime pins.
pub fn sample_env_drift_report() -> EnvDriftReport {
    let envs = vec![
        SparkEnvironmentSpec {
            workspace: "Analytics-Dev".into(),
            env_name: "env_core_analytics".into(),
            stage: "Dev".into(),
            runtime_version: Some("1.3".into()),
            spark_properties: BTreeMap::from([
                ("spark.sql.shuffle.partitions".into(), "200".into()),
                ("spark.fabric.resourceProfile".into(), "writeHeavy".into()),
            ]),
            pypi_packages: BTreeMap::from([
                ("great-expectations".into(), "0.18.19".into()),
                ("pydantic".into(), "2.7.1".into()),
                ("polars".into(), "0.20.25".into()),
            ]),
            conda_packages: BTreeMap::from([("pandas".into(), "2.2.2".into())]),
            custom_wheels: vec!["acme_transforms-2.4.0-py3-none-any.whl".into()],
        },
        SparkEnvironmentSpec {
            workspace: "Analytics-Test".into(),
            env_name: "env_core_analytics".into(),
            stage: "Test".into(),
            runtime_version: Some("1.3".into()),
            spark_properties: BTreeMap::from([
                ("spark.sql.shuffle.partitions".into(), "200".into()),
                ("spark.fabric.resourceProfile".into(), "writeHeavy".into()),
            ]),
            pypi_packages: BTreeMap::from([
                ("great-expectations".into(), "0.18.12".into()),
                ("pydantic".into(), "2.7.1".into()),
            ]),
            conda_packages: BTreeMap::from([("pandas".into(), "2.2.2".into())]),
            custom_wheels: vec!["acme_transforms-2.3.1-py3-none-any.whl".into()],
        },
        SparkEnvironmentSpec {
            workspace: "Analytics-Prod".into(),
            env_name: "env_core_analytics".into(),
            stage: "Prod".into(),
            runtime_version: Some("1.2".into()),
            spark_properties: BTreeMap::from([
                ("spark.sql.shuffle.partitions".into(), "64".into()),
                (
                    "spark.fabric.resourceProfile".into(),
                    "readHeavyForSpark".into(),
                ),
            ]),
            pypi_packages: BTreeMap::from([
                ("great-expectations".into(), "0.18.12".into()),
                ("pydantic".into(), "2.6.4".into()),
            ]),
            conda_packages: BTreeMap::from([("pandas".into(), "2.1.4".into())]),
            custom_wheels: vec!["acme_transforms-2.3.0-py3-none-any.whl".into()],
        },
    ];

    let notebooks = vec![
        NotebookRuntimePin {
            workspace: "Analytics-Prod".into(),
            notebook_name: "nb_legacy_finance_close".into(),
            attached_environment: None,
            runtime_version: "1.1".into(),
        },
        NotebookRuntimePin {
            workspace: "Analytics-Prod".into(),
            notebook_name: "nb_customer_churn_score".into(),
            attached_environment: Some("env_core_analytics".into()),
            runtime_version: "1.2".into(),
        },
        NotebookRuntimePin {
            workspace: "Analytics-Dev".into(),
            notebook_name: "nb_orders_silver".into(),
            attached_environment: Some("env_core_analytics".into()),
            runtime_version: "1.3".into(),
        },
    ];

    audit_environment_drift(&envs, &notebooks)
}

fn escape_md(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedPart, PartKind};

    fn text_part(path: &str, text: &str) -> DecodedPart {
        DecodedPart {
            path: path.to_string(),
            kind: PartKind::Yaml,
            bytes: text.as_bytes().to_vec(),
            sha256: String::new(),
            text: Some(text.to_string()),
        }
    }

    #[test]
    fn parses_spark_environment_definition_parts() {
        let def = DecodedDefinition {
            format: None,
            parts: vec![
                text_part(
                    "Setting/Sparkcompute.yml",
                    "runtime_version: \"1.3\"\nspark_conf:\n  spark.sql.shuffle.partitions: \"200\"\n  spark.fabric.resourceProfile: writeHeavy # comment\n",
                ),
                text_part(
                    "Libraries/PublicLibraries/environment.yml",
                    "dependencies:\n  - python=3.11\n  - pandas=2.2.2\n  - pip:\n    - pydantic==2.7.1\n    - polars>=0.20.0\n",
                ),
                DecodedPart {
                    path: "Libraries/CustomLibraries/acme_utils-1.4.0-py3-none-any.whl".into(),
                    kind: PartKind::Binary,
                    bytes: vec![0, 1, 2],
                    sha256: String::new(),
                    text: None,
                },
            ],
            rejected: Vec::new(),
        };

        let spec = parse_spark_environment("Analytics-Dev", "env_core", "Dev", &def);
        assert_eq!(spec.runtime_version.as_deref(), Some("1.3"));
        assert_eq!(
            spec.spark_properties
                .get("spark.sql.shuffle.partitions")
                .map(String::as_str),
            Some("200")
        );
        assert_eq!(
            spec.spark_properties
                .get("spark.fabric.resourceProfile")
                .map(String::as_str),
            Some("writeHeavy")
        );
        assert_eq!(
            spec.conda_packages.get("pandas").map(String::as_str),
            Some("2.2.2")
        );
        assert_eq!(
            spec.pypi_packages.get("pydantic").map(String::as_str),
            Some("2.7.1")
        );
        assert_eq!(
            spec.pypi_packages.get("polars").map(String::as_str),
            Some(">=0.20.0")
        );
        assert_eq!(
            spec.custom_wheels,
            vec!["acme_utils-1.4.0-py3-none-any.whl".to_string()]
        );
    }

    #[test]
    fn classifies_deprecated_and_supported_runtimes() {
        let r11 = classify_fabric_runtime("1.1");
        assert_eq!(r11.status, RuntimeSupportStatus::EndOfSupport);
        assert_eq!(r11.upgrade_target.as_deref(), Some("1.3 (Spark 3.5)"));

        let r12 = classify_fabric_runtime("Spark 3.4");
        assert_eq!(r12.status, RuntimeSupportStatus::Deprecated);
        assert_eq!(r12.upgrade_target.as_deref(), Some("1.3 (Spark 3.5)"));

        let r13 = classify_fabric_runtime("1.3");
        assert_eq!(r13.status, RuntimeSupportStatus::Supported);
        assert!(r13.upgrade_target.is_none());
    }

    #[test]
    fn audits_drift_and_deprecated_pins_across_stages() {
        let report = sample_env_drift_report();
        assert_eq!(report.stages, vec!["Dev", "Test", "Prod"]);
        assert_eq!(report.environments_audited, 3);
        assert_eq!(report.notebooks_audited, 3);

        let categories: BTreeSet<DriftCategory> =
            report.drift_entries.iter().map(|e| e.category).collect();
        assert!(categories.contains(&DriftCategory::RuntimeVersion));
        assert!(categories.contains(&DriftCategory::PypiPackage));
        assert!(categories.contains(&DriftCategory::CondaPackage));
        assert!(categories.contains(&DriftCategory::CustomWheel));
        assert!(categories.contains(&DriftCategory::SparkProperty));

        assert_eq!(report.deprecated_environments.len(), 1);
        assert_eq!(report.deprecated_environments[0].stage, "Prod");
        assert_eq!(report.deprecated_notebooks.len(), 2);
    }

    #[test]
    fn exporters_round_trip_and_format_cleanly() {
        let report = sample_env_drift_report();
        let json = env_drift_to_json(&report);
        let parsed: EnvDriftReport = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, report);

        let md = env_drift_to_markdown(&report).replace("\r\n", "\n");
        assert!(md.contains("# Spark Environment & Library Drift Audit"));
        assert!(md.contains("## Cross-Stage Drift"));
        assert!(md.contains("## Deprecated Notebook Runtime Pins"));

        let csv = env_drift_to_csv(&report).replace("\r\n", "\n");
        assert!(csv.contains("record_type,severity,environment_or_workspace"));
        assert!(csv.contains("deprecated_notebook"));
    }
}
