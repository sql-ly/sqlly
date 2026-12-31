//! Checks KQL against the catalog before anyone sees it, with the same
//! analysis the editor uses, reported in the shape SQL validation reports.

use sqlly_ai::catalog::{
    CatalogObjectKind, CatalogStore, GroundedObject, SqlIntent, SqlIssueCode, SqlIssueSeverity,
    SqlValidationIssue, SqlValidationResult, StoredObject,
};
use sqlly_core::{ConnectionProfile, StudioError, StudioResult};
use sqlly_intel::kql::{
    KqlColumn, KqlDiagnostic, KqlEntityKind, KqlSchema, KqlSeverity, KqlTable, KqlType, diagnostics,
};
use sqlly_intel::query::safety::kusto::first_non_read;
use sqlly_lang::kql::lexer::lex;
use sqlly_lang::kql::pipeline::{StatementKind, parse_queries};

use crate::catalog::TenantScopePolicy;
use crate::kusto_agent::{self, Commands};

/// Judges KQL for one database.
pub struct KqlChecker {
    schema: KqlSchema,
    objects: Vec<StoredObject>,
    database: Option<String>,
    tenant_required: bool,
}

impl KqlChecker {
    pub fn new(store: &CatalogStore, profile: &ConnectionProfile) -> StudioResult<Self> {
        let objects = store
            .live_objects()
            .map_err(|error| StudioError::Connection(error.to_string()))?;
        let tables = objects
            .iter()
            .map(|object| {
                let described = object
                    .to_catalog_object()
                    .map_err(|error| StudioError::Connection(error.to_string()))?;
                let columns = described
                    .columns
                    .iter()
                    .map(|column| {
                        let kind = column.type_name.as_deref().unwrap_or_default();
                        KqlColumn::new(column.name.clone(), KqlType::parse(kind))
                    })
                    .collect();
                let mut table = KqlTable::new(described.name, columns);
                table.kind = match described.kind {
                    CatalogObjectKind::Table => KqlEntityKind::Table,
                    CatalogObjectKind::View => KqlEntityKind::MaterializedView,
                    _ => KqlEntityKind::Function,
                };
                Ok(table)
            })
            .collect::<StudioResult<Vec<_>>>()?;
        let database = profile.database.clone().filter(|name| !name.is_empty());
        Ok(Self {
            schema: KqlSchema::new(database.clone().unwrap_or_default(), tables),
            objects,
            database,
            tenant_required: false,
        })
    }

    /// Reports that a tenant filter this database requires is not checked.
    pub fn with_tenant_scope(mut self, tenant: &TenantScopePolicy) -> Self {
        self.tenant_required = !tenant.disabled;
        self
    }

    pub fn check(&self, kql: &str) -> SqlValidationResult {
        let mut issues = self.shape_issues(kql);
        if issues.is_empty() {
            issues.extend(self.safety_issue(kql));
            // Without a catalog every name would look unknown.
            if !self.schema.tables.is_empty() {
                issues.extend(
                    diagnostics(kql, &self.schema)
                        .iter()
                        .map(|finding| as_issue(kql, finding)),
                );
            }
            if self.tenant_required {
                issues.push(issue(
                    SqlIssueCode::TenantScopeMissingPredicate,
                    SqlIssueSeverity::Warning,
                    "This database uses a tenant filter, and SQLLY cannot check one in KQL. Check \
                     the query yourself.",
                ));
            }
        }
        let requires_confirmation = has(&issues, SqlIssueSeverity::RequireConfirmation);
        SqlValidationResult {
            is_valid: !requires_confirmation && !has(&issues, SqlIssueSeverity::Error),
            requires_confirmation,
            detected_intent: detected_intent(kql),
            referenced_objects: self.referenced(kql),
            referenced_columns: Vec::new(),
            issues,
        }
    }

    /// What stops the text from being one query at all.
    fn shape_issues(&self, kql: &str) -> Vec<SqlValidationIssue> {
        let script = parse_queries(kql);
        let runs = script
            .statements
            .iter()
            .filter(|statement| {
                matches!(
                    statement.kind,
                    StatementKind::Tabular | StatementKind::Command
                )
            })
            .count();
        let text = sqlly_lang::kql::directives::normalize(kql);
        let unreadable = sqlly_lang::kql::reading::unsure(&text, &lex(&text)).is_some();
        if unreadable {
            vec![issue(
                SqlIssueCode::ParseError,
                SqlIssueSeverity::Error,
                "Part of this text cannot be read as KQL, such as a string that never ends.",
            )]
        } else if runs == 0 {
            vec![issue(
                SqlIssueCode::EmptyStatement,
                SqlIssueSeverity::Error,
                "There is no query here.",
            )]
        } else if runs > 1 {
            vec![issue(
                SqlIssueCode::MultipleStatements,
                SqlIssueSeverity::Error,
                "Write one query, with let statements before it if it needs them.",
            )]
        } else {
            Vec::new()
        }
    }

    /// Anything an agent may not run needs a person to agree to it.
    fn safety_issue(&self, kql: &str) -> Option<SqlValidationIssue> {
        let refusal = kusto_agent::check(kql, self.database.as_deref(), Commands::Refuse).err()?;
        let message = refusal.strip_prefix("refused: ").unwrap_or(&refusal);
        Some(issue(
            SqlIssueCode::DestructiveRequiresConfirmation,
            SqlIssueSeverity::RequireConfirmation,
            message,
        ))
    }

    fn referenced(&self, kql: &str) -> Vec<GroundedObject> {
        let names = kusto_agent::mentions(kql).names;
        self.objects
            .iter()
            .filter(|object| names.contains(&object.name.to_lowercase()))
            .map(|object| GroundedObject {
                object_key: object.object_key.clone(),
                namespace: object.namespace.clone(),
                name: object.name.clone(),
                object_type: object.kind.as_str().to_string(),
            })
            .collect()
    }
}

fn detected_intent(kql: &str) -> SqlIntent {
    let kinds: Vec<StatementKind> = parse_queries(kql)
        .statements
        .iter()
        .map(|statement| statement.kind)
        .collect();
    if kinds.contains(&StatementKind::Command) && first_non_read(kql).is_some() {
        SqlIntent::Ddl
    } else if kinds.is_empty() {
        SqlIntent::Unknown
    } else {
        SqlIntent::Select
    }
}

fn has(issues: &[SqlValidationIssue], severity: SqlIssueSeverity) -> bool {
    issues.iter().any(|issue| issue.severity == severity)
}

fn issue(
    code: SqlIssueCode,
    severity: SqlIssueSeverity,
    message: impl Into<String>,
) -> SqlValidationIssue {
    SqlValidationIssue {
        code,
        severity,
        message: message.into(),
        identifier: None,
        object_keys: Vec::new(),
        span: None,
    }
}

/// An unknown name blocks a query nobody has read yet, though the editor only
/// warns about it while a person is typing.
fn as_issue(kql: &str, finding: &KqlDiagnostic) -> SqlValidationIssue {
    let (code, severity) = match (finding.code, finding.severity) {
        ("KQL001", _) => (SqlIssueCode::UnresolvedTable, SqlIssueSeverity::Error),
        ("KQL002", _) => (SqlIssueCode::UnresolvedColumn, SqlIssueSeverity::Error),
        // Any other mistake is one the model can correct from the message.
        (_, KqlSeverity::Error) => (SqlIssueCode::UnresolvedColumn, SqlIssueSeverity::Error),
        (_, KqlSeverity::Warning) => (SqlIssueCode::LexicalAmbiguity, SqlIssueSeverity::Warning),
        (_, KqlSeverity::Info) => (SqlIssueCode::LexicalAmbiguity, SqlIssueSeverity::Info),
    };
    SqlValidationIssue {
        identifier: kql
            .get(finding.start..finding.end)
            .filter(|text| !text.is_empty() && text.len() <= 200)
            .map(str::to_string),
        ..issue(code, severity, finding.message.clone())
    }
}

#[cfg(test)]
mod tests {
    use sqlly_ai::catalog::{CatalogColumn, CatalogObject, CatalogSource, SourceKind};
    use sqlly_core::{DatabaseType, SecretProvider, SecretRef};

    use super::*;

    fn profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "adx",
            "https://help.kusto.windows.net",
            "app-id",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        profile.database_type = DatabaseType::Kusto;
        profile.database = Some("Logs".into());
        profile
    }

    fn orders() -> CatalogObject {
        CatalogObject {
            schema: Some("Logs".into()),
            name: "Orders".into(),
            kind: CatalogObjectKind::Table,
            columns: [("At", "datetime"), ("Amount", "real")]
                .into_iter()
                .zip(1..)
                .map(|((name, kind), ordinal)| CatalogColumn {
                    name: name.into(),
                    type_name: Some(kind.into()),
                    ordinal,
                    nullable: true,
                })
                .collect(),
            primary_key: vec![],
            foreign_keys: vec![],
            parameters: vec![],
            definition: None,
            source: CatalogSource {
                kind: SourceKind::Database,
                path: None,
                create_date: None,
                modify_date: None,
            },
        }
    }

    fn checker(objects: &[CatalogObject]) -> KqlChecker {
        let store = CatalogStore::open_in_memory().unwrap();
        store.sync(objects).unwrap();
        KqlChecker::new(&store, &profile()).unwrap()
    }

    fn codes(result: &SqlValidationResult) -> Vec<SqlIssueCode> {
        result.issues.iter().map(|issue| issue.code).collect()
    }

    #[test]
    fn a_grounded_query_is_valid_and_names_its_table() {
        let result = checker(&[orders()])
            .check("Orders | where At > ago(1d) | summarize sum(Amount) by bin(At, 1h)");
        assert!(result.is_valid, "{:?}", result.issues);
        assert_eq!(result.detected_intent, SqlIntent::Select);
        assert_eq!(result.referenced_objects[0].name, "Orders");
    }

    #[test]
    fn invented_names_are_errors_the_model_may_correct() {
        for (kql, code) in [
            ("Ghosts | take 1", SqlIssueCode::UnresolvedTable),
            (
                "Orders | where Ghost > 1 | take 1",
                SqlIssueCode::UnresolvedColumn,
            ),
        ] {
            let result = checker(&[orders()]).check(kql);
            assert!(!result.is_valid, "{kql}");
            assert!(codes(&result).contains(&code), "{kql}: {result:?}");
            assert!(result.has_only_retryable_errors(), "{kql}");
        }
    }

    #[test]
    fn a_query_that_writes_or_calls_out_waits_for_a_person() {
        for kql in [
            ".drop table Orders",
            "evaluate http_request('https://x')",
            "cluster('other').database('Logs').Orders",
        ] {
            let result = checker(&[orders()]).check(kql);
            assert!(result.requires_confirmation, "{kql}");
            assert!(!result.is_valid);
            assert!(!result.has_only_retryable_errors());
        }
        assert_eq!(
            checker(&[]).check(".drop table Orders").detected_intent,
            SqlIntent::Ddl
        );
    }

    #[test]
    fn empty_broken_and_double_answers_are_errors() {
        for (kql, code) in [
            ("", SqlIssueCode::EmptyStatement),
            ("let a = 1;", SqlIssueCode::EmptyStatement),
            ("Orders | where Name == 'open", SqlIssueCode::ParseError),
            (
                "Orders | take 1; Orders | take 2",
                SqlIssueCode::MultipleStatements,
            ),
            (
                "Orders | take 1\n\nOrders | take 2",
                SqlIssueCode::MultipleStatements,
            ),
        ] {
            let result = checker(&[orders()]).check(kql);
            assert_eq!(codes(&result), [code], "{kql}");
            assert!(!result.is_valid);
        }
    }

    #[test]
    fn without_a_catalog_names_are_not_called_unknown() {
        let result = checker(&[]).check("Anything | take 1");
        assert!(result.is_valid, "{:?}", result.issues);
    }

    #[test]
    fn an_unchecked_tenant_filter_is_mentioned() {
        let tenant = TenantScopePolicy {
            disabled: false,
            ..Default::default()
        };
        let result = checker(&[orders()])
            .with_tenant_scope(&tenant)
            .check("Orders | where At > ago(1d) | take 1");
        assert!(codes(&result).contains(&SqlIssueCode::TenantScopeMissingPredicate));
        assert!(result.is_valid);
    }
}
