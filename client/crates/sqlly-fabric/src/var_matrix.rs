//! Variable Library & Deployment Rule Matrix.
//!
//! Parses Fabric `VariableLibrary` definitions (`variables.json` +
//! `valueSets/*.json`) and Deployment Pipeline parameter rules, compares every
//! variable and rule side-by-side across stages (`Dev`, `Test`, `Prod`, or
//! custom stages), and flags missing overrides, blank non-Dev values, leaked
//! Dev/Test references in Prod, and unmatched or no-op deployment rules.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::definition::DecodedDefinition;

/// One variable declared in a Fabric `VariableLibrary` (`variables.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableSpec {
    pub name: String,
    pub value_type: String,
    pub default_value: String,
    pub note: Option<String>,
}

/// Parsed Fabric `VariableLibrary` definition with default variables and
/// per-stage `valueSets/*.json` overrides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableLibrarySpec {
    pub library_name: String,
    pub variables: Vec<VariableSpec>,
    /// `stage_name -> (variable_name -> override_value)`
    pub value_sets: BTreeMap<String, BTreeMap<String, String>>,
}

/// One Deployment Pipeline parameter/data-source rule targeting a stage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentParamRule {
    pub item_name: String,
    pub rule_type: String,
    pub source_value: String,
    pub target_value: String,
    pub stage: String,
}

/// Origin of a row in a [`VariableMatrix`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MatrixRowSource {
    VariableLibrary {
        library_name: String,
    },
    DeploymentRule {
        item_name: String,
        rule_type: String,
    },
}

/// One variable or deployment rule displayed side-by-side across stages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableMatrixRow {
    pub source: MatrixRowSource,
    pub key: String,
    pub value_type: String,
    pub default_value: Option<String>,
    /// Effective value per stage (`None` when not defined/overridden for that stage).
    pub values_by_stage: BTreeMap<String, Option<String>>,
    /// Stages that explicitly supplied an override or rule value.
    pub overridden_stages: Vec<String>,
}

/// Categories of configuration issues detected in a [`VariableMatrix`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MatrixFindingKind {
    MissingOverride,
    EmptyValue,
    LeakedEnvReference,
    UnmatchedDeploymentRule,
}

impl MatrixFindingKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::MissingOverride => "Missing Override",
            Self::EmptyValue => "Empty Value",
            Self::LeakedEnvReference => "Leaked Env Reference",
            Self::UnmatchedDeploymentRule => "Unmatched Deployment Rule",
        }
    }
}

/// Severity of a variable matrix finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MatrixSeverity {
    Info,
    Warning,
    Critical,
}

impl MatrixSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Warning => "Warning",
            Self::Critical => "Critical",
        }
    }
}

/// One actionable finding from auditing variables and deployment rules.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixFinding {
    pub kind: MatrixFindingKind,
    pub severity: MatrixSeverity,
    pub stage: String,
    pub key: String,
    pub value: Option<String>,
    pub summary: String,
    pub detail: String,
}

/// Side-by-side stage matrix of Fabric Variable Libraries and Deployment Rules
/// with automated configuration audit findings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableMatrix {
    pub stages: Vec<String>,
    pub rows: Vec<VariableMatrixRow>,
    pub findings: Vec<MatrixFinding>,
}

/// Parses a Fabric `VariableLibrary` [`DecodedDefinition`] (`variables.json`
/// and `valueSets/*.json`) into a [`VariableLibrarySpec`].
pub fn parse_variable_library(
    library_name: &str,
    def: &DecodedDefinition,
) -> Result<VariableLibrarySpec, String> {
    let vars_part = def
        .parts
        .iter()
        .find(|p| {
            p.path
                .rsplit('/')
                .next()
                .is_some_and(|f| f.eq_ignore_ascii_case("variables.json"))
        })
        .ok_or_else(|| format!("variable library `{library_name}` is missing `variables.json`"))?;

    let vars_text = vars_part
        .text
        .as_deref()
        .ok_or_else(|| "variables.json is not valid UTF-8 text".to_string())?;
    let vars_json: Value =
        serde_json::from_str(vars_text.strip_prefix('\u{feff}').unwrap_or(vars_text))
            .map_err(|e| format!("invalid variables.json: {e}"))?;

    let arr = vars_json
        .get("variables")
        .and_then(Value::as_array)
        .ok_or_else(|| "variables.json is missing a `variables` array".to_string())?;

    let mut variables: Vec<VariableSpec> = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(name) = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let value_type = entry
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("String")
            .to_string();
        let default_value = json_value_to_string(entry.get("value"));
        let note = entry
            .get("note")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        variables.push(VariableSpec {
            name: name.to_string(),
            value_type,
            default_value,
            note,
        });
    }

    let mut value_sets: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for part in &def.parts {
        let lower = part.path.to_ascii_lowercase();
        if !lower.contains("valuesets/") || !lower.ends_with(".json") {
            continue;
        }
        let Some(text) = part.text.as_deref() else {
            continue;
        };
        let val: Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text))
            .map_err(|e| format!("invalid value set `{}`: {e}", part.path))?;

        let fallback_stage = part
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&part.path)
            .trim_end_matches(".json")
            .trim_end_matches(".JSON");
        let stage_name = val
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_stage)
            .to_string();

        let overrides_arr = val
            .get("variableOverrides")
            .or_else(|| val.get("overrides"))
            .or_else(|| val.get("variables"))
            .and_then(Value::as_array);

        let stage_map = value_sets.entry(stage_name).or_default();
        if let Some(items) = overrides_arr {
            for item in items {
                let Some(name) = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let value = json_value_to_string(item.get("value"));
                stage_map.insert(name.to_string(), value);
            }
        }
    }

    Ok(VariableLibrarySpec {
        library_name: library_name.to_string(),
        variables,
        value_sets,
    })
}

fn json_value_to_string(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Builds a [`VariableMatrix`] comparing all variables and deployment parameter
/// rules across stages and auditing for configuration defects.
///
/// If `stages` is empty, stages are collected automatically from all value sets
/// and deployment rules in canonical order (`Dev`, `Test`, `Prod`, then custom).
pub fn build_variable_matrix(
    libraries: &[VariableLibrarySpec],
    rules: &[DeploymentParamRule],
    stages: &[String],
) -> VariableMatrix {
    let stage_list: Vec<String> = if !stages.is_empty() {
        stages.to_vec()
    } else {
        let mut set: BTreeSet<String> = BTreeSet::new();
        for lib in libraries {
            for s in lib.value_sets.keys() {
                set.insert(s.clone());
            }
        }
        for rule in rules {
            if !rule.stage.trim().is_empty() {
                set.insert(rule.stage.clone());
            }
        }
        if set.is_empty() {
            vec!["Dev".to_string(), "Test".to_string(), "Prod".to_string()]
        } else {
            let mut out: Vec<String> = set.into_iter().collect();
            out.sort_by(|a, b| stage_rank(a).cmp(&stage_rank(b)).then_with(|| a.cmp(b)));
            out
        }
    };

    let stage_set: BTreeSet<&str> = stage_list.iter().map(String::as_str).collect();

    // Collect known Dev/Test GUIDs and URLs/hostnames so we can detect if they leak into Prod.
    let mut non_prod_fingerprints: BTreeMap<String, String> = BTreeMap::new();
    for lib in libraries {
        for (stage, overrides) in &lib.value_sets {
            if is_non_prod_stage(stage) {
                for val in overrides.values() {
                    record_fingerprints(val, stage, &mut non_prod_fingerprints);
                }
            }
        }
        // Default values that look like Dev values also contribute fingerprints.
        for var in &lib.variables {
            if contains_non_prod_token(&var.default_value).is_some() {
                record_fingerprints(
                    &var.default_value,
                    "Default/Dev",
                    &mut non_prod_fingerprints,
                );
            }
        }
    }
    for rule in rules {
        if is_non_prod_stage(&rule.stage) {
            record_fingerprints(&rule.target_value, &rule.stage, &mut non_prod_fingerprints);
        }
        if contains_non_prod_token(&rule.source_value).is_some() {
            record_fingerprints(&rule.source_value, "Source", &mut non_prod_fingerprints);
        }
    }

    let mut rows: Vec<VariableMatrixRow> = Vec::new();
    let mut findings: Vec<MatrixFinding> = Vec::new();

    // 1. Variable Library rows & checks.
    for lib in libraries {
        for var in &lib.variables {
            let mut values_by_stage: BTreeMap<String, Option<String>> = BTreeMap::new();
            let mut overridden_stages: Vec<String> = Vec::new();

            for stage in &stage_list {
                let explicit = lib
                    .value_sets
                    .get(stage)
                    .and_then(|m| m.get(&var.name))
                    .cloned();
                if explicit.is_some() {
                    overridden_stages.push(stage.clone());
                }
                let effective = explicit.clone().or_else(|| {
                    if !var.default_value.is_empty() {
                        Some(var.default_value.clone())
                    } else {
                        None
                    }
                });
                values_by_stage.insert(stage.clone(), effective);
            }

            let has_any_override = !overridden_stages.is_empty();
            for stage in &stage_list {
                let explicit = lib.value_sets.get(stage).and_then(|m| m.get(&var.name));
                let effective = values_by_stage.get(stage).and_then(|o| o.as_deref());

                // MissingOverride: variable has overrides elsewhere (or a Dev-like default)
                // but lacks an explicit override in Prod or Test.
                if explicit.is_none()
                    && !is_dev_stage(stage)
                    && (has_any_override || contains_non_prod_token(&var.default_value).is_some())
                {
                    let severity = if is_prod_stage(stage) {
                        MatrixSeverity::Critical
                    } else {
                        MatrixSeverity::Warning
                    };
                    findings.push(MatrixFinding {
                        kind: MatrixFindingKind::MissingOverride,
                        severity,
                        stage: stage.clone(),
                        key: var.name.clone(),
                        value: effective.map(str::to_string),
                        summary: format!(
                            "Variable `{}` has no explicit `{}` override",
                            var.name, stage
                        ),
                        detail: format!(
                            "Variable `{}` in library `{}` relies on its default value in `{}` instead of an explicit stage value set override.",
                            var.name, lib.library_name, stage
                        ),
                    });
                }

                // EmptyValue: blank value in a non-Dev stage.
                if !is_dev_stage(stage) {
                    let is_empty = match explicit {
                        Some(v) => v.trim().is_empty(),
                        None => effective.is_none_or(|v| v.trim().is_empty()),
                    };
                    if is_empty {
                        findings.push(MatrixFinding {
                            kind: MatrixFindingKind::EmptyValue,
                            severity: if is_prod_stage(stage) {
                                MatrixSeverity::Critical
                            } else {
                                MatrixSeverity::Warning
                            },
                            stage: stage.clone(),
                            key: var.name.clone(),
                            value: Some(String::new()),
                            summary: format!(
                                "Variable `{}` is blank in `{}`",
                                var.name, stage
                            ),
                            detail: format!(
                                "Variable `{}` in library `{}` resolves to an empty string in non-Dev stage `{}`.",
                                var.name, lib.library_name, stage
                            ),
                        });
                    }
                }

                // LeakedEnvReference: Dev/Test URL, hostname, connection string, or workspace GUID in Prod.
                if is_prod_stage(stage)
                    && let Some(val) = effective
                    && let Some(reason) = detect_leaked_env_reference(val, &non_prod_fingerprints)
                {
                    findings.push(MatrixFinding {
                        kind: MatrixFindingKind::LeakedEnvReference,
                        severity: MatrixSeverity::Critical,
                        stage: stage.clone(),
                        key: var.name.clone(),
                        value: Some(val.to_string()),
                        summary: format!(
                            "Prod variable `{}` contains non-Prod reference ({reason})",
                            var.name
                        ),
                        detail: format!(
                            "Variable `{}` in `{}` resolves to `{}` which matches {reason}.",
                            var.name, stage, val
                        ),
                    });
                }
            }

            rows.push(VariableMatrixRow {
                source: MatrixRowSource::VariableLibrary {
                    library_name: lib.library_name.clone(),
                },
                key: var.name.clone(),
                value_type: var.value_type.clone(),
                default_value: Some(var.default_value.clone()),
                values_by_stage,
                overridden_stages,
            });
        }
    }

    // 2. Deployment Pipeline parameter rules.
    // Group rules by (item_name, rule_type, source_value) so each rule appears as a row across stages.
    let mut rule_groups: BTreeMap<(&str, &str, &str), Vec<&DeploymentParamRule>> = BTreeMap::new();
    for rule in rules {
        rule_groups
            .entry((
                rule.item_name.as_str(),
                rule.rule_type.as_str(),
                rule.source_value.as_str(),
            ))
            .or_default()
            .push(rule);
    }

    for ((item_name, rule_type, source_value), group) in rule_groups {
        let mut values_by_stage: BTreeMap<String, Option<String>> =
            stage_list.iter().map(|s| (s.clone(), None)).collect();
        let mut overridden_stages: Vec<String> = Vec::new();
        let rule_key = format!("{item_name}::{rule_type}");

        for rule in &group {
            if stage_set.contains(rule.stage.as_str()) {
                values_by_stage.insert(rule.stage.clone(), Some(rule.target_value.clone()));
                if !overridden_stages.contains(&rule.stage) {
                    overridden_stages.push(rule.stage.clone());
                }
            } else {
                findings.push(MatrixFinding {
                    kind: MatrixFindingKind::UnmatchedDeploymentRule,
                    severity: MatrixSeverity::Warning,
                    stage: rule.stage.clone(),
                    key: rule_key.clone(),
                    value: Some(rule.target_value.clone()),
                    summary: format!(
                        "Deployment rule for `{item_name}` targets unknown stage `{}`",
                        rule.stage
                    ),
                    detail: format!(
                        "{} rule on `{item_name}` targets stage `{}`, which is not in the configured stages ({}).",
                        rule.rule_type,
                        rule.stage,
                        stage_list.join(", ")
                    ),
                });
            }

            // Unmatched / no-op deployment rule checks.
            if rule.source_value.trim().is_empty() {
                findings.push(MatrixFinding {
                    kind: MatrixFindingKind::UnmatchedDeploymentRule,
                    severity: MatrixSeverity::Warning,
                    stage: rule.stage.clone(),
                    key: rule_key.clone(),
                    value: Some(rule.target_value.clone()),
                    summary: format!(
                        "Deployment rule for `{item_name}` has an empty source value"
                    ),
                    detail: format!(
                        "{} rule on `{item_name}` for stage `{}` has an empty source value and will not match any upstream parameter.",
                        rule.rule_type, rule.stage
                    ),
                });
            } else if rule.target_value.trim().is_empty() {
                findings.push(MatrixFinding {
                    kind: MatrixFindingKind::EmptyValue,
                    severity: if is_prod_stage(&rule.stage) {
                        MatrixSeverity::Critical
                    } else {
                        MatrixSeverity::Warning
                    },
                    stage: rule.stage.clone(),
                    key: rule_key.clone(),
                    value: Some(String::new()),
                    summary: format!(
                        "Deployment rule for `{item_name}` sets an empty target in `{}`",
                        rule.stage
                    ),
                    detail: format!(
                        "{} rule on `{item_name}` replaces `{}` with an empty string in `{}`.",
                        rule.rule_type, rule.source_value, rule.stage
                    ),
                });
            } else if rule
                .source_value
                .trim()
                .eq_ignore_ascii_case(rule.target_value.trim())
            {
                findings.push(MatrixFinding {
                    kind: MatrixFindingKind::UnmatchedDeploymentRule,
                    severity: MatrixSeverity::Warning,
                    stage: rule.stage.clone(),
                    key: rule_key.clone(),
                    value: Some(rule.target_value.clone()),
                    summary: format!(
                        "Deployment rule for `{item_name}` has identical source and target"
                    ),
                    detail: format!(
                        "{} rule on `{item_name}` for stage `{}` maps `{}` to itself (no-op).",
                        rule.rule_type, rule.stage, rule.source_value
                    ),
                });
            }

            if is_prod_stage(&rule.stage)
                && let Some(reason) =
                    detect_leaked_env_reference(&rule.target_value, &non_prod_fingerprints)
            {
                findings.push(MatrixFinding {
                    kind: MatrixFindingKind::LeakedEnvReference,
                    severity: MatrixSeverity::Critical,
                    stage: rule.stage.clone(),
                    key: rule_key.clone(),
                    value: Some(rule.target_value.clone()),
                    summary: format!(
                        "Prod deployment rule for `{item_name}` contains non-Prod reference ({reason})"
                    ),
                    detail: format!(
                        "{} rule on `{item_name}` targets `{}` in `{}` which matches {reason}.",
                        rule.rule_type, rule.target_value, rule.stage
                    ),
                });
            }
        }

        rows.push(VariableMatrixRow {
            source: MatrixRowSource::DeploymentRule {
                item_name: item_name.to_string(),
                rule_type: rule_type.to_string(),
            },
            key: rule_key,
            value_type: rule_type.to_string(),
            default_value: Some(source_value.to_string()),
            values_by_stage,
            overridden_stages,
        });
    }

    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.stage.cmp(&b.stage))
            .then_with(|| a.key.cmp(&b.key))
    });

    VariableMatrix {
        stages: stage_list,
        rows,
        findings,
    }
}

fn record_fingerprints(val: &str, stage: &str, map: &mut BTreeMap<String, String>) {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return;
    }
    for guid in extract_guids(trimmed) {
        map.entry(guid).or_insert_with(|| format!("{stage} GUID"));
    }
    if trimmed.contains("://")
        || trimmed.contains(".database.windows.net")
        || trimmed.contains(".fabric.microsoft.com")
    {
        map.entry(trimmed.to_ascii_lowercase())
            .or_insert_with(|| format!("{stage} endpoint"));
    }
}

fn detect_leaked_env_reference(
    val: &str,
    non_prod_fingerprints: &BTreeMap<String, String>,
) -> Option<String> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(tok) = contains_non_prod_token(trimmed) {
        return Some(format!("non-prod token `{tok}`"));
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(origin) = non_prod_fingerprints.get(&lower) {
        return Some(format!("matches {origin}"));
    }
    for guid in extract_guids(trimmed) {
        if let Some(origin) = non_prod_fingerprints.get(&guid) {
            return Some(format!("workspace/resource GUID `{guid}` from {origin}"));
        }
    }
    None
}

/// Checks for whole-token non-prod environment markers (`dev`, `test`, `qa`,
/// `uat`, `staging`, `nonprod`, `localhost`, `127.0.0.1`) separated by URL,
/// path, hostname, or punctuation boundaries so words like `"product"` or
/// `"devices"` never trigger false positives.
fn contains_non_prod_token(val: &str) -> Option<&'static str> {
    let lower = val.to_ascii_lowercase();
    if lower.contains("127.0.0.1") {
        return Some("127.0.0.1");
    }
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        match token {
            "dev" => return Some("dev"),
            "development" => return Some("development"),
            "test" => return Some("test"),
            "qa" => return Some("qa"),
            "uat" => return Some("uat"),
            "staging" => return Some("staging"),
            "nonprod" => return Some("nonprod"),
            "localhost" => return Some("localhost"),
            _ => {}
        }
    }
    None
}

/// Extracts lowercase 8-4-4-4-12 hex GUIDs from `text`.
fn extract_guids(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    if bytes.len() < 36 {
        return out;
    }
    let mut i = 0;
    while i + 36 <= bytes.len() {
        let slice = &bytes[i..i + 36];
        let hyphens_ok =
            slice[8] == b'-' && slice[13] == b'-' && slice[18] == b'-' && slice[23] == b'-';
        if hyphens_ok
            && slice
                .iter()
                .enumerate()
                .all(|(idx, b)| matches!(idx, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
            && let Ok(s) = std::str::from_utf8(slice)
        {
            out.push(s.to_ascii_lowercase());
            i += 36;
            continue;
        }
        i += 1;
    }
    out
}

fn is_dev_stage(stage: &str) -> bool {
    matches!(stage.to_ascii_lowercase().as_str(), "dev" | "development")
}

fn is_prod_stage(stage: &str) -> bool {
    matches!(
        stage.to_ascii_lowercase().as_str(),
        "prod" | "production" | "prd"
    )
}

fn is_non_prod_stage(stage: &str) -> bool {
    matches!(
        stage.to_ascii_lowercase().as_str(),
        "dev" | "development" | "test" | "qa" | "uat" | "staging"
    )
}

fn stage_rank(stage: &str) -> u8 {
    match stage.to_ascii_lowercase().as_str() {
        "dev" | "development" => 0,
        "test" | "qa" | "uat" | "staging" => 1,
        "prod" | "production" | "prd" => 2,
        _ => 3,
    }
}

/// Exports a [`VariableMatrix`] as pretty-printed JSON.
pub fn variable_matrix_to_json(matrix: &VariableMatrix) -> String {
    serde_json::to_string_pretty(matrix).unwrap_or_else(|_| "{}".to_string())
}

/// Exports a [`VariableMatrix`] as a Markdown table and findings report.
pub fn variable_matrix_to_markdown(matrix: &VariableMatrix) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Variable Library & Deployment Rule Matrix\n");
    let _ = writeln!(out, "- **Stages**: {}", matrix.stages.join(", "));
    let _ = writeln!(out, "- **Entries**: {}", matrix.rows.len());
    let _ = writeln!(out, "- **Findings**: {}\n", matrix.findings.len());

    let _ = writeln!(out, "## Stage Matrix\n");
    let mut header = String::from("| Source | Key | Type | Default |");
    let mut sep = String::from("| --- | --- | --- | --- |");
    for stage in &matrix.stages {
        let _ = write!(header, " {} |", escape_md(stage));
        sep.push_str(" --- |");
    }
    let _ = writeln!(out, "{header}");
    let _ = writeln!(out, "{sep}");

    for row in &matrix.rows {
        let src = match &row.source {
            MatrixRowSource::VariableLibrary { library_name } => format!("VarLib:{library_name}"),
            MatrixRowSource::DeploymentRule {
                item_name,
                rule_type,
            } => format!("Rule:{item_name} ({rule_type})"),
        };
        let _ = write!(
            out,
            "| {} | {} | {} | {} |",
            escape_md(&src),
            escape_md(&row.key),
            escape_md(&row.value_type),
            escape_md(row.default_value.as_deref().unwrap_or("-"))
        );
        for stage in &matrix.stages {
            let val = row
                .values_by_stage
                .get(stage)
                .and_then(|v| v.as_deref())
                .unwrap_or("_(none)_");
            let _ = write!(out, " {} |", escape_md(val));
        }
        out.push('\n');
    }

    if !matrix.findings.is_empty() {
        let _ = writeln!(out, "\n## Audit Findings\n");
        let _ = writeln!(out, "| Severity | Kind | Stage | Key | Summary |");
        let _ = writeln!(out, "| --- | --- | --- | --- | --- |");
        for f in &matrix.findings {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                f.severity.label(),
                f.kind.label(),
                escape_md(&f.stage),
                escape_md(&f.key),
                escape_md(&f.summary)
            );
        }
    }

    out
}

/// Exports a [`VariableMatrix`] as RFC 4180 CSV with LF line endings.
pub fn variable_matrix_to_csv(matrix: &VariableMatrix) -> String {
    let mut out = String::new();
    let mut header = vec![
        "source".to_string(),
        "key".to_string(),
        "value_type".to_string(),
        "default_value".to_string(),
    ];
    header.extend(matrix.stages.iter().map(|s| format!("stage_{s}")));
    out.push_str(&header.join(","));
    out.push('\n');

    for row in &matrix.rows {
        let src = match &row.source {
            MatrixRowSource::VariableLibrary { library_name } => format!("VarLib:{library_name}"),
            MatrixRowSource::DeploymentRule {
                item_name,
                rule_type,
            } => format!("Rule:{item_name}:{rule_type}"),
        };
        let mut fields = vec![
            csv_escape(&src),
            csv_escape(&row.key),
            csv_escape(&row.value_type),
            csv_escape(row.default_value.as_deref().unwrap_or("")),
        ];
        for stage in &matrix.stages {
            let val = row
                .values_by_stage
                .get(stage)
                .and_then(|v| v.as_deref())
                .unwrap_or("");
            fields.push(csv_escape(val));
        }
        out.push_str(&fields.join(","));
        out.push('\n');
    }
    out
}

/// Returns a synthetic [`VariableMatrix`] demonstrating all four audit finding
/// categories across Dev, Test, and Prod.
pub fn sample_variable_matrix() -> VariableMatrix {
    let lib = VariableLibrarySpec {
        library_name: "vl_core_platform".into(),
        variables: vec![
            VariableSpec {
                name: "LAKEHOUSE_WORKSPACE_ID".into(),
                value_type: "Guid".into(),
                default_value: "11111111-2222-3333-4444-555555555555".into(),
                note: Some("Target Lakehouse workspace GUID".into()),
            },
            VariableSpec {
                name: "ERP_API_BASE_URL".into(),
                value_type: "String".into(),
                default_value: "https://erp-dev.internal.contoso.com/v2".into(),
                note: None,
            },
            VariableSpec {
                name: "NOTIFICATION_WEBHOOK".into(),
                value_type: "String".into(),
                default_value: "https://hooks.contoso.com/dev-alerts".into(),
                note: None,
            },
            VariableSpec {
                name: "RETENTION_DAYS".into(),
                value_type: "Integer".into(),
                default_value: "30".into(),
                note: None,
            },
        ],
        value_sets: BTreeMap::from([
            (
                "Dev".into(),
                BTreeMap::from([
                    (
                        "LAKEHOUSE_WORKSPACE_ID".into(),
                        "11111111-2222-3333-4444-555555555555".into(),
                    ),
                    (
                        "ERP_API_BASE_URL".into(),
                        "https://erp-dev.internal.contoso.com/v2".into(),
                    ),
                    ("RETENTION_DAYS".into(), "7".into()),
                ]),
            ),
            (
                "Test".into(),
                BTreeMap::from([
                    (
                        "LAKEHOUSE_WORKSPACE_ID".into(),
                        "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
                    ),
                    (
                        "ERP_API_BASE_URL".into(),
                        "https://erp-test.internal.contoso.com/v2".into(),
                    ),
                    ("NOTIFICATION_WEBHOOK".into(), String::new()),
                    ("RETENTION_DAYS".into(), "14".into()),
                ]),
            ),
            (
                "Prod".into(),
                BTreeMap::from([
                    // Leaked Dev GUID inside Prod!
                    (
                        "LAKEHOUSE_WORKSPACE_ID".into(),
                        "11111111-2222-3333-4444-555555555555".into(),
                    ),
                    // Leaked Dev URL inside Prod!
                    (
                        "ERP_API_BASE_URL".into(),
                        "https://erp-dev.internal.contoso.com/v2".into(),
                    ),
                    // NOTIFICATION_WEBHOOK intentionally omitted -> MissingOverride
                    ("RETENTION_DAYS".into(), "90".into()),
                ]),
            ),
        ]),
    };

    let rules = vec![
        DeploymentParamRule {
            item_name: "sm_sales_core".into(),
            rule_type: "DataSourceRule".into(),
            source_value: "sql-dev.database.windows.net".into(),
            target_value: "sql-prod.database.windows.net".into(),
            stage: "Prod".into(),
        },
        DeploymentParamRule {
            item_name: "pl_ingest_orders".into(),
            rule_type: "ParameterRule".into(),
            source_value: "lh_bronze".into(),
            target_value: "lh_bronze".into(), // No-op -> UnmatchedDeploymentRule
            stage: "Prod".into(),
        },
    ];

    build_variable_matrix(&[lib], &rules, &[])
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

    fn json_part(path: &str, text: &str) -> DecodedPart {
        DecodedPart {
            path: path.to_string(),
            kind: PartKind::Json,
            bytes: text.as_bytes().to_vec(),
            sha256: String::new(),
            text: Some(text.to_string()),
        }
    }

    #[test]
    fn parses_variable_library_and_value_sets() {
        let def = DecodedDefinition {
            format: None,
            parts: vec![
                json_part(
                    "variables.json",
                    r#"{
                        "variables": [
                            { "name": "API_HOST", "type": "String", "value": "https://api-dev.example.com" },
                            { "name": "BATCH_SIZE", "type": "Integer", "value": 500 }
                        ]
                    }"#,
                ),
                json_part(
                    "valueSets/Prod.json",
                    r#"{
                        "name": "Prod",
                        "variableOverrides": [
                            { "name": "API_HOST", "value": "https://api.example.com" },
                            { "name": "BATCH_SIZE", "value": 2000 }
                        ]
                    }"#,
                ),
            ],
            rejected: Vec::new(),
        };

        let spec = parse_variable_library("vl_app", &def).unwrap();
        assert_eq!(spec.variables.len(), 2);
        assert_eq!(spec.variables[1].default_value, "500");
        assert_eq!(
            spec.value_sets["Prod"]["API_HOST"],
            "https://api.example.com"
        );
        assert_eq!(spec.value_sets["Prod"]["BATCH_SIZE"], "2000");
    }

    #[test]
    fn detects_all_four_finding_categories() {
        let matrix = sample_variable_matrix();
        assert_eq!(matrix.stages, vec!["Dev", "Test", "Prod"]);

        let kinds: BTreeSet<MatrixFindingKind> = matrix.findings.iter().map(|f| f.kind).collect();
        assert!(kinds.contains(&MatrixFindingKind::MissingOverride));
        assert!(kinds.contains(&MatrixFindingKind::EmptyValue));
        assert!(kinds.contains(&MatrixFindingKind::LeakedEnvReference));
        assert!(kinds.contains(&MatrixFindingKind::UnmatchedDeploymentRule));
    }

    #[test]
    fn does_not_false_positive_on_product_or_devices_in_prod() {
        let lib = VariableLibrarySpec {
            library_name: "vl_clean".into(),
            variables: vec![VariableSpec {
                name: "CATALOG_URL".into(),
                value_type: "String".into(),
                default_value: "https://devices.product.contoso.com/api".into(),
                note: None,
            }],
            value_sets: BTreeMap::from([(
                "Prod".into(),
                BTreeMap::from([(
                    "CATALOG_URL".into(),
                    "https://devices.product.contoso.com/api".into(),
                )]),
            )]),
        };
        let matrix = build_variable_matrix(&[lib], &[], &["Prod".into()]);
        assert!(
            !matrix
                .findings
                .iter()
                .any(|f| f.kind == MatrixFindingKind::LeakedEnvReference)
        );
    }

    #[test]
    fn exporters_round_trip_and_format_cleanly() {
        let matrix = sample_variable_matrix();
        let json = variable_matrix_to_json(&matrix);
        let parsed: VariableMatrix = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, matrix);

        let md = variable_matrix_to_markdown(&matrix).replace("\r\n", "\n");
        assert!(md.contains("# Variable Library & Deployment Rule Matrix"));
        assert!(md.contains("## Audit Findings"));

        let csv = variable_matrix_to_csv(&matrix).replace("\r\n", "\n");
        assert!(
            csv.starts_with(
                "source,key,value_type,default_value,stage_Dev,stage_Test,stage_Prod\n"
            )
        );
        assert!(csv.contains("LAKEHOUSE_WORKSPACE_ID"));
    }
}
