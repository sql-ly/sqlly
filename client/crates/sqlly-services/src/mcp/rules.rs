//! The rules a person set in SQLLY, as they apply to an agent: sensitive-column
//! masking and per-database tenant scoping. Read from the same files the app
//! writes, so changing a rule in the app changes what an agent sees on its
//! next call.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;
use sqlly_core::ConnectionProfile;

use crate::catalog::TenantScopePolicy;
pub use crate::masking::MASKED;
pub(in crate::mcp) use crate::masking::identifiers;
use crate::masking::{MaskingRules, should_mask};

/// Files older than this had tenant scoping reset by the app on load.
const TENANT_SCOPE_RESET_VERSION: u32 = 2;

pub trait RulesSource: Send + Sync {
    fn masking(&self) -> MaskingRules;
    /// The rules for the text of a database error, or `None` when they cannot
    /// be read: nothing of the error may be told then.
    fn masking_for_errors(&self) -> Option<MaskingRules> {
        Some(self.masking())
    }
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

/// The app's file of masking rules.
pub fn masking_rules_path() -> PathBuf {
    settings_dir().join("masking-rules.json")
}

impl FileRules {
    /// The app's masking rules, or `None` when there is a file that cannot be
    /// read. [`RulesSource::masking`] takes that for "no rules".
    pub fn readable_masking() -> Option<MaskingRules> {
        read_masking(&masking_rules_path())
    }
}

fn read_masking(path: &std::path::Path) -> Option<MaskingRules> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(MaskingRules::default()),
        Err(_) => None,
    }
}

impl RulesSource for FileRules {
    fn masking(&self) -> MaskingRules {
        std::fs::read_to_string(masking_rules_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn masking_for_errors(&self) -> Option<MaskingRules> {
        Self::readable_masking()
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

/// What a database said about running `sql` on `profile`, without the masked
/// values it may quote. Without `rules`, which could not be read then, nothing
/// of it.
pub fn error_without_masked_values(
    rules: Option<&MaskingRules>,
    profile: &ConnectionProfile,
    sql: &str,
    message: &str,
) -> String {
    let Some(rules) = rules else {
        return "The error text is left out: SQLly could not read the masking rules.".into();
    };
    let engine = profile.database_type;
    crate::masking::mask_error_values_on(engine, rules, &profile.masking, sql, message)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::masking::columns_for_ai;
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
        columns_for_ai(&MaskingRules::default(), &profile().masking, sql, &columns).hidden
    }

    #[test]
    fn a_damaged_rules_file_is_not_the_same_as_none() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("masking-rules.json");
        assert_eq!(read_masking(&path), Some(MaskingRules::default()));
        std::fs::write(&path, "{ \"include\": [").expect("write");
        assert_eq!(read_masking(&path), None);
        std::fs::write(&path, [0xff, 0xfe, 0x00]).expect("write");
        assert_eq!(read_masking(&path), None);
        let saved = serde_json::to_string(&MaskingRules::default()).expect("json");
        std::fs::write(&path, saved).expect("write");
        assert_eq!(read_masking(&path), Some(MaskingRules::default()));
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
    fn an_error_is_left_out_when_the_rules_cannot_be_read() {
        let error = "Conversion failed when converting the varchar value 'x1' to data type int.";
        let sql = "SELECT id FROM t";
        let rules = MaskingRules::default();
        let told = error_without_masked_values(Some(&rules), &profile(), sql, error);
        assert_eq!(told, error);
        let told = error_without_masked_values(None, &profile(), sql, error);
        assert!(!told.contains("x1") && told.contains("left out"), "{told}");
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
            columns_for_ai(&off, &profile().masking, sql, &columns).hidden,
            [false]
        );
        let mut exempt = profile();
        exempt.masking.exclude.push(sqlly_core::MaskRule {
            pattern: "password".into(),
            scope: sqlly_core::RuleScope::ColumnName,
        });
        assert_eq!(
            columns_for_ai(&MaskingRules::default(), &exempt.masking, sql, &columns).hidden,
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
