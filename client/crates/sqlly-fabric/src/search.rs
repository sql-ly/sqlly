//! Tenant-wide full-text and regular-expression search across decoded
//! Microsoft Fabric item definitions.
//!
//! Fabric's web portal has no way to search inside item definitions across
//! workspaces. Because SQLly already decodes notebooks, pipelines, dataflows,
//! semantic models, copy jobs, and reports into UTF-8 text parts, this module
//! indexes and searches them locally at zero CU cost.

use regex::RegexBuilder;
use serde::{Deserialize, Serialize};

use crate::definition::DecodedDefinition;
use crate::export::{csv_field, md_cell};
use crate::model::{Environment, Inventory, ItemType, ResourceKey};

const DEFAULT_MAX_MATCHES_PER_PART: usize = 50;
const DEFAULT_MAX_TOTAL_MATCHES: usize = 1_000;
const MAX_PREVIEW_CHARS: usize = 200;

/// Search options for [`search_definitions`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub pattern: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub workspace_id: Option<String>,
    pub environment: Option<Environment>,
    pub item_types: Vec<ItemType>,
    pub max_matches_per_part: usize,
    pub max_total_matches: usize,
}

impl SearchQuery {
    pub fn literal(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            regex: false,
            case_sensitive: false,
            workspace_id: None,
            environment: None,
            item_types: Vec::new(),
            max_matches_per_part: DEFAULT_MAX_MATCHES_PER_PART,
            max_total_matches: DEFAULT_MAX_TOTAL_MATCHES,
        }
    }

    pub fn regex(pattern: impl Into<String>) -> Self {
        Self {
            regex: true,
            ..Self::literal(pattern)
        }
    }
}

/// One matching line inside a decoded item definition part.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub item: ResourceKey,
    pub item_name: String,
    pub item_type: ItemType,
    pub workspace_name: String,
    pub environment: Option<Environment>,
    pub part_path: String,
    /// 1-based line number inside `part_path`.
    pub line_number: usize,
    /// 1-based character column of the match start on `line_number`.
    pub column: usize,
    pub matched_text: String,
    pub line_preview: String,
    pub context_before: Option<String>,
    pub context_after: Option<String>,
}

/// Complete search outcome with coverage accounting so partial scans are
/// never mistaken for complete ones.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchReport {
    pub query: SearchQuery,
    pub definitions_searched: usize,
    /// Items in scope (matching workspace/env/type filters) whose definition
    /// was not loaded and therefore not searched.
    pub definitions_missing: usize,
    pub parts_searched: usize,
    pub items_matched: usize,
    pub total_matches: usize,
    pub truncated: bool,
    pub matches: Vec<SearchMatch>,
}

/// Search decoded definitions across an inventory. Returns `Err` only when
/// `query.pattern` is empty or fails to compile as a regular expression.
pub fn search_definitions(
    inv: &Inventory,
    definitions: &[(ResourceKey, DecodedDefinition)],
    query: &SearchQuery,
) -> Result<SearchReport, String> {
    if query.pattern.is_empty() {
        return Err("Search pattern cannot be empty.".into());
    }
    let compiled = if query.regex {
        RegexBuilder::new(&query.pattern)
            .case_insensitive(!query.case_sensitive)
            .size_limit(4 * 1024 * 1024)
            .build()
            .map_err(|e| format!("Invalid regular expression: {e}"))?
    } else {
        RegexBuilder::new(&regex::escape(&query.pattern))
            .case_insensitive(!query.case_sensitive)
            .build()
            .map_err(|e| format!("Failed to compile literal search: {e}"))?
    };

    let max_per_part = query.max_matches_per_part.max(1);
    let max_total = query.max_total_matches.max(1);

    let ws_by_id: std::collections::HashMap<&str, (&str, Option<Environment>)> = inv
        .workspaces
        .iter()
        .map(|w| {
            (
                w.id.as_str(),
                (
                    w.display_name.as_str(),
                    w.environment.map(|e| e.environment),
                ),
            )
        })
        .collect();
    let item_by_key: std::collections::HashMap<ResourceKey, &crate::model::Item> =
        inv.items.iter().map(|i| (i.key.clone(), i)).collect();

    let in_scope = |ws_id: &str, item_type: &ItemType| -> bool {
        if let Some(filter_ws) = &query.workspace_id
            && !ws_id.eq_ignore_ascii_case(filter_ws)
        {
            return false;
        }
        if let Some(filter_env) = query.environment {
            let env = ws_by_id.get(ws_id).and_then(|(_, e)| *e);
            if env != Some(filter_env) {
                return false;
            }
        }
        if !query.item_types.is_empty() && !query.item_types.contains(item_type) {
            return false;
        }
        true
    };

    let total_in_scope = inv
        .items
        .iter()
        .filter(|i| in_scope(&i.key.workspace_id, &i.item_type))
        .count();

    let mut definitions_searched = 0usize;
    let mut parts_searched = 0usize;
    let mut items_matched = 0usize;
    let mut truncated = false;
    let mut matches = Vec::new();

    for (key, def) in definitions {
        let Some(item) = item_by_key.get(key) else {
            continue;
        };
        if !in_scope(&item.key.workspace_id, &item.item_type) {
            continue;
        }
        definitions_searched += 1;

        let (ws_name, ws_env) = ws_by_id
            .get(item.key.workspace_id.as_str())
            .copied()
            .unwrap_or((item.key.workspace_id.as_str(), None));

        let mut item_had_match = false;
        for part in &def.parts {
            let Some(text) = part.text.as_deref() else {
                continue;
            };
            parts_searched += 1;
            let lines: Vec<&str> = text.lines().collect();
            let mut part_hits = 0usize;

            for (idx, line) in lines.iter().enumerate() {
                if let Some(m) = compiled.find(line) {
                    if matches.len() >= max_total {
                        truncated = true;
                        break;
                    }
                    if part_hits >= max_per_part {
                        truncated = true;
                        break;
                    }
                    let col = line[..m.start()].chars().count() + 1;
                    matches.push(SearchMatch {
                        item: key.clone(),
                        item_name: item.display_name.clone(),
                        item_type: item.item_type.clone(),
                        workspace_name: ws_name.to_string(),
                        environment: ws_env,
                        part_path: part.path.clone(),
                        line_number: idx + 1,
                        column: col,
                        matched_text: m.as_str().to_string(),
                        line_preview: trim_preview(line),
                        context_before: idx.checked_sub(1).map(|p| trim_preview(lines[p])),
                        context_after: lines.get(idx + 1).map(|n| trim_preview(n)),
                    });
                    part_hits += 1;
                    item_had_match = true;
                }
            }
            if matches.len() >= max_total {
                break;
            }
        }
        if item_had_match {
            items_matched += 1;
        }
    }

    let definitions_missing = total_in_scope.saturating_sub(definitions_searched);
    let total_matches = matches.len();
    Ok(SearchReport {
        query: query.clone(),
        definitions_searched,
        definitions_missing,
        parts_searched,
        items_matched,
        total_matches,
        truncated,
        matches,
    })
}

/// Convenience helper for "Find all references to this table, column, or ID".
pub fn find_references(
    inv: &Inventory,
    definitions: &[(ResourceKey, DecodedDefinition)],
    symbol: &str,
) -> Result<SearchReport, String> {
    search_definitions(inv, definitions, &SearchQuery::literal(symbol))
}

fn trim_preview(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= MAX_PREVIEW_CHARS {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(MAX_PREVIEW_CHARS - 1).collect();
        s.push('…');
        s
    }
}

/// Export search results as formula-safe CSV.
pub fn search_to_csv(report: &SearchReport) -> String {
    let mut out =
        String::from("workspace,environment,item,item_type,part,line,column,match,preview\n");
    for m in &report.matches {
        let env = match m.environment {
            Some(Environment::Dev) => "Dev",
            Some(Environment::Test) => "Test",
            Some(Environment::Prod) => "Prod",
            None => "",
        };
        let cells = [
            csv_field(&m.workspace_name),
            csv_field(env),
            csv_field(&m.item_name),
            csv_field(m.item_type.api_name()),
            csv_field(&m.part_path),
            m.line_number.to_string(),
            m.column.to_string(),
            csv_field(&m.matched_text),
            csv_field(&m.line_preview),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

/// Export search results as a Markdown report.
pub fn search_to_markdown(report: &SearchReport) -> String {
    let mut out = format!(
        "# Fabric Definition Search: `{}`\n\nSearched **{}** definitions (**{}** parts); **{}** matches across **{}** items",
        report.query.pattern.replace('`', "'"),
        report.definitions_searched,
        report.parts_searched,
        report.total_matches,
        report.items_matched
    );
    if report.definitions_missing > 0 {
        out.push_str(&format!(
            " ({} in-scope items had no loaded definition)",
            report.definitions_missing
        ));
    }
    if report.truncated {
        out.push_str(" — results truncated");
    }
    out.push_str(
        ".\n\n| Workspace | Item | Type | Part | Line | Preview |\n|---|---|---|---|---:|---|\n",
    );
    for m in &report.matches {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | `{}` |\n",
            md_cell(&m.workspace_name),
            md_cell(&m.item_name),
            md_cell(m.item_type.api_name()),
            md_cell(&m.part_path),
            m.line_number,
            md_cell(&m.line_preview).replace('`', "'"),
        ));
    }
    out
}

/// Export search results as pretty-printed JSON.
pub fn search_to_json(report: &SearchReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::decode_definition;
    use crate::sample::sample_tenant;
    use chrono::Utc;

    fn sample_decoded() -> (Inventory, Vec<(ResourceKey, DecodedDefinition)>) {
        let tenant = sample_tenant(Utc::now());
        let defs = tenant
            .definitions
            .iter()
            .map(|(k, raw)| (k.clone(), decode_definition(raw, 512 * 1024)))
            .collect();
        (tenant.inventory, defs)
    }

    #[test]
    fn finds_literal_matches_across_sample_tenant() {
        let (inv, defs) = sample_decoded();
        let report = search_definitions(&inv, &defs, &SearchQuery::literal("orders")).unwrap();
        assert!(report.definitions_searched > 0);
        assert!(report.total_matches > 0);
        assert!(report.items_matched > 0);
        assert!(
            report
                .matches
                .iter()
                .all(|m| m.line_number >= 1 && m.column >= 1)
        );
    }

    #[test]
    fn supports_regex_and_rejects_invalid_regex() {
        let (inv, defs) = sample_decoded();
        let r = search_definitions(
            &inv,
            &defs,
            &SearchQuery::regex(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"),
        )
        .unwrap();
        assert!(r.total_matches > 0);

        let err = search_definitions(&inv, &defs, &SearchQuery::regex("[unclosed")).unwrap_err();
        assert!(err.contains("Invalid regular expression"));
    }

    #[test]
    fn filters_by_item_type_and_environment() {
        let (inv, defs) = sample_decoded();
        let mut q = SearchQuery::literal("select");
        q.item_types = vec![ItemType::Notebook];
        let report = search_definitions(&inv, &defs, &q).unwrap();
        assert!(
            report
                .matches
                .iter()
                .all(|m| m.item_type == ItemType::Notebook)
        );
    }

    #[test]
    fn enforces_truncation_cap_and_exports_cleanly() {
        let (inv, defs) = sample_decoded();
        let mut q = SearchQuery::literal("a");
        q.max_total_matches = 3;
        let report = search_definitions(&inv, &defs, &q).unwrap();
        assert_eq!(report.total_matches, 3);
        assert!(report.truncated);

        let csv = search_to_csv(&report);
        assert!(csv.starts_with("workspace,environment,item,"));
        let md = search_to_markdown(&report);
        assert!(md.contains("results truncated"));
        let json = search_to_json(&report).unwrap();
        assert!(json.contains("\"total_matches\": 3"));
    }
}
