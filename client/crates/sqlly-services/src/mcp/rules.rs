//! The rules a person set in SQLLY, as they apply to an agent: sensitive-column
//! masking and per-database tenant scoping. Read from the same files the app
//! writes, so changing a rule in the app changes what an agent sees on its
//! next call.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;
use sqlly_core::ConnectionProfile;
use sqlly_intel::query::column_provenance::StatementProvenance;

use crate::catalog::TenantScopePolicy;
use crate::masking::{MaskingRules, should_mask};

/// What a masked cell reads as.
pub const MASKED: &str = "[masked]";

/// Files older than this had tenant scoping reset by the app on load.
const TENANT_SCOPE_RESET_VERSION: u32 = 2;

pub trait RulesSource: Send + Sync {
    fn masking(&self) -> MaskingRules;
    fn tenant_scope(&self, server: &str, database: &str) -> TenantScopePolicy;
}

pub struct FileRules;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TenantMode {
    #[default]
    Off,
    Allowed,
    Warn,
    Required,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct TenantEntry {
    #[serde(default)]
    mode: TenantMode,
    #[serde(default)]
    column: String,
}

#[derive(Debug, Default, Deserialize)]
struct TenantFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    databases: HashMap<String, TenantEntry>,
}

/// Where the app keeps its settings files.
fn settings_dir() -> PathBuf {
    if let Ok(path) = std::env::var("SQLLY_MCP_SETTINGS_DIR") {
        return PathBuf::from(path);
    }
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
}

impl RulesSource for FileRules {
    fn masking(&self) -> MaskingRules {
        std::fs::read_to_string(settings_dir().join("masking-rules.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn tenant_scope(&self, server: &str, database: &str) -> TenantScopePolicy {
        std::fs::read_to_string(settings_dir().join("tenant-scoping.json"))
            .ok()
            .map(|text| parse_tenant_scope(&text, server, database))
            .unwrap_or_default()
    }
}

fn parse_tenant_scope(text: &str, server: &str, database: &str) -> TenantScopePolicy {
    let Ok(file) = serde_json::from_str::<TenantFile>(text) else {
        return TenantScopePolicy::default();
    };
    if file.version < TENANT_SCOPE_RESET_VERSION {
        return TenantScopePolicy::default();
    }
    let key = format!(
        "{}\u{1f}{}",
        server.trim().to_lowercase(),
        database.trim().to_lowercase()
    );
    let Some(entry) = file.databases.get(&key) else {
        return TenantScopePolicy::default();
    };
    let column = entry.column.trim();
    TenantScopePolicy {
        disabled: matches!(entry.mode, TenantMode::Off | TenantMode::Allowed),
        fail_closed: entry.mode == TenantMode::Required,
        tenant_column_folds: (!column.is_empty()).then(|| vec![column.to_lowercase()]),
    }
}

/// Whether one column of a known table is masked on this connection.
pub fn column_is_masked(
    rules: &MaskingRules,
    profile: &ConnectionProfile,
    table: &str,
    column: &str,
) -> bool {
    should_mask(rules, &profile.masking, column, Some(table))
}

/// Which result columns to mask.
///
/// A column is masked when its own name matches a rule, or when the column it
/// was read from does (`SELECT ssn AS x`). When the statement mentions a
/// masked column and a result column's source cannot be traced, that result
/// column is masked too: hiding a harmless value is better than showing a
/// secret one.
pub fn masked_columns(
    rules: &MaskingRules,
    profile: &ConnectionProfile,
    sql: &str,
    columns: &[String],
    whole_rows: bool,
) -> Vec<bool> {
    if !rules.enabled {
        return vec![false; columns.len()];
    }
    let words = identifiers(sql);
    // A `table.column` rule counts when both of its names appear.
    let mentions_masked = whole_rows
        || words.iter().any(|name| {
            should_mask(rules, &profile.masking, name, None)
                || words
                    .iter()
                    .take(MAX_TABLE_WORDS)
                    .any(|table| should_mask(rules, &profile.masking, name, Some(table)))
        });
    // With one SELECT there is no derived table or CTE to rename a column on
    // the way out, so the select list alone names the source.
    let single_select = words
        .iter()
        .filter(|word| word.eq_ignore_ascii_case("select"))
        .count()
        == 1;
    let provenance = StatementProvenance::parse(sql);
    columns
        .iter()
        .enumerate()
        .map(|(index, name)| {
            if should_mask(rules, &profile.masking, name, None) {
                return true;
            }
            let occurrences = columns
                .iter()
                .filter(|other| other.eq_ignore_ascii_case(name))
                .count();
            let Some(provenance) = provenance.as_ref() else {
                return mentions_masked;
            };
            if let Some(origin) = provenance.resolve_origin(name, index, occurrences) {
                let table = origin.table.last().map(String::as_str);
                return should_mask(rules, &profile.masking, &origin.column, table);
            }
            match provenance.resolve(name, index, occurrences) {
                Some(source) if single_select => {
                    should_mask(rules, &profile.masking, &source.column, None)
                }
                _ => mentions_masked,
            }
        })
        .collect()
}

/// Words considered as the table half of a `table.column` rule.
const MAX_TABLE_WORDS: usize = 200;

/// Whether `sql` turns a whole row into one value (JSON, XML, a record), which
/// returns columns the statement never names.
pub fn serializes_whole_rows(sql: &str) -> bool {
    identifiers(sql).iter().any(|word| {
        let word = word.to_ascii_lowercase();
        word.contains("json") || word.contains("xml") || word == "hstore" || word == "text"
    })
}

/// Identifier-shaped words in `sql`, string literals and comments left out.
pub(in crate::mcp) fn identifiers(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            i += 1;
            while i < chars.len() {
                if chars[i] == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() {
                if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    i += 2;
                    break;
                }
                i += 1;
            }
        } else if c == '$' && chars.get(i + 1) == Some(&'$') {
            i += 2;
            while i < chars.len() {
                if chars[i] == '$' && chars.get(i + 1) == Some(&'$') {
                    i += 2;
                    break;
                }
                i += 1;
            }
        } else if let Some(close) = match c {
            '[' => Some(']'),
            '"' => Some('"'),
            '`' => Some('`'),
            _ => None,
        } {
            let start = i + 1;
            i = start;
            while i < chars.len() && chars[i] != close {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
            i += 1;
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || matches!(chars[i], '_' | '$')) {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    fn profile() -> ConnectionProfile {
        ConnectionProfile::sql_login(
            "dev",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        )
    }

    fn masked(sql: &str, columns: &[&str]) -> Vec<bool> {
        let columns: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
        masked_columns(&MaskingRules::default(), &profile(), sql, &columns, false)
    }

    #[test]
    fn a_masked_name_is_masked() {
        assert_eq!(
            masked("SELECT id, password FROM users", &["id", "password"]),
            [false, true]
        );
    }

    #[test]
    fn an_alias_does_not_unmask_a_column() {
        assert_eq!(
            masked("SELECT u.id, u.ssn AS note FROM users u", &["id", "note"]),
            [false, true]
        );
    }

    #[test]
    fn an_expression_over_a_masked_column_is_masked() {
        assert_eq!(masked("SELECT UPPER(ssn) AS x FROM users", &["x"]), [true]);
    }

    #[test]
    fn a_word_in_a_string_or_comment_masks_nothing() {
        assert_eq!(
            masked(
                "SELECT COUNT(*) AS n FROM notes WHERE kind = 'password' -- ssn",
                &["n"]
            ),
            [false]
        );
    }

    #[test]
    fn the_off_switch_and_a_connection_exemption_are_honoured() {
        let columns = vec!["password".to_string()];
        let off = MaskingRules {
            enabled: false,
            ..MaskingRules::default()
        };
        let sql = "SELECT password FROM users";
        assert_eq!(
            masked_columns(&off, &profile(), sql, &columns, false),
            [false]
        );
        let mut exempt = profile();
        exempt.masking.exclude.push(sqlly_core::MaskRule {
            pattern: "password".into(),
            scope: sqlly_core::RuleScope::ColumnName,
        });
        assert_eq!(
            masked_columns(&MaskingRules::default(), &exempt, sql, &columns, false),
            [false]
        );
    }

    #[test]
    fn block_comments_and_dollar_quotes_do_not_produce_identifiers() {
        let words = identifiers("SELECT /* password */ $$secret$$, id FROM users");
        assert!(words.iter().any(|w| w.eq_ignore_ascii_case("id")));
        assert!(!words.iter().any(|w| w.eq_ignore_ascii_case("password")));
        assert!(!words.iter().any(|w| w.eq_ignore_ascii_case("secret")));
    }

    #[test]
    fn tenant_scope_reads_the_apps_file() {
        let json = "{\"version\":4,\"databases\":{\"srv\\u001fapp\":{\"mode\":\"required\",\"column\":\"OrgId\"}}}";
        let policy = parse_tenant_scope(json, " SRV ", "App");
        assert!(!policy.disabled && policy.fail_closed);
        assert_eq!(policy.tenant_column_folds, Some(vec!["orgid".to_string()]));
        assert!(parse_tenant_scope(json, "srv", "other").disabled);
        let old = json.replace("\"version\":4", "\"version\":1");
        assert!(parse_tenant_scope(&old, "srv", "app").disabled);
    }
}
