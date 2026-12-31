//! Checks DAX against the catalog before anyone sees it, with the same
//! analysis the editor uses, reported in the shape SQL validation reports.

use sqlly_ai::catalog::{
    CatalogObjectKind, CatalogStore, GroundedObject, SqlIntent, SqlIssueCode, SqlIssueSeverity,
    SqlValidationIssue, SqlValidationResult, StoredObject,
};
use sqlly_core::{StudioError, StudioResult};
use sqlly_intel::dax::{DaxColumn, DaxSchema, DaxTable, diagnostics};
use sqlly_intel::kql::{KqlDiagnostic, KqlSeverity};
use sqlly_intel::query::safety::dax::first_non_query;
use sqlly_intel::semantic_model::answer::MEASURE_TYPE;
use sqlly_lang::dax::lexer::{TokenKind, lex};
use sqlly_lang::dax::{QueryLanguage, queries, unquote};

use crate::catalog::TenantScopePolicy;

/// Judges DAX for one semantic model.
pub struct DaxChecker {
    schema: DaxSchema,
    objects: Vec<StoredObject>,
    tenant_required: bool,
}

impl DaxChecker {
    pub fn new(store: &CatalogStore) -> StudioResult<Self> {
        let failed = |error: String| StudioError::Connection(error);
        let objects = store
            .live_objects()
            .map_err(|error| failed(error.to_string()))?;
        let mut tables = Vec::new();
        for object in &objects {
            let described = object
                .to_catalog_object()
                .map_err(|error| failed(error.to_string()))?;
            if !matches!(
                described.kind,
                CatalogObjectKind::Table | CatalogObjectKind::View
            ) {
                continue;
            }
            let columns = described.columns.into_iter().map(|column| {
                let data_type = column.type_name.unwrap_or_default();
                DaxColumn {
                    name: column.name,
                    measure: data_type.eq_ignore_ascii_case(MEASURE_TYPE),
                    data_type,
                    description: None,
                }
            });
            tables.push(DaxTable {
                name: described.name,
                description: None,
                columns: columns.collect(),
            });
        }
        Ok(Self {
            schema: DaxSchema { tables },
            objects,
            tenant_required: false,
        })
    }

    /// Reports that a tenant filter this database requires is not checked.
    pub fn with_tenant_scope(mut self, tenant: &TenantScopePolicy) -> Self {
        self.tenant_required = !tenant.disabled;
        self
    }

    pub fn check(&self, dax: &str) -> SqlValidationResult {
        let all = queries(dax);
        let mut issues = Vec::new();
        let mut error = |code, message: &str| {
            issues.push(issue(code, SqlIssueSeverity::Error, message));
        };
        let is_dax = all.iter().all(|query| query.language == QueryLanguage::Dax);
        if all.is_empty() {
            error(SqlIssueCode::EmptyStatement, "There is no query here.");
        } else if !is_dax {
            // Text in another language counts as no query, so that the model is
            // asked again.
            error(
                SqlIssueCode::EmptyStatement,
                "This is not a DAX query. Write one that starts with EVALUATE, or with DEFINE \
                 and then EVALUATE.",
            );
        } else if all.len() > 1 {
            error(
                SqlIssueCode::MultipleStatements,
                "Write one query, with DEFINE before it if it needs that.",
            );
        } else {
            issues.extend(
                diagnostics(dax, &self.schema)
                    .iter()
                    .map(|finding| as_issue(dax, finding)),
            );
            if self.tenant_required {
                issues.push(issue(
                    SqlIssueCode::TenantScopeMissingPredicate,
                    SqlIssueSeverity::Warning,
                    "This connection uses a tenant filter, and SQLLY cannot check one in DAX. \
                     Check the query yourself.",
                ));
            }
        }
        let reads = is_dax && !all.is_empty() && first_non_query(dax).is_none();
        SqlValidationResult {
            is_valid: !issues
                .iter()
                .any(|issue| issue.severity == SqlIssueSeverity::Error),
            // SQLLY sends nothing to a model that could change it, so there is
            // nothing to confirm.
            requires_confirmation: false,
            detected_intent: if reads {
                SqlIntent::Select
            } else {
                SqlIntent::Unknown
            },
            referenced_objects: self.referenced(dax),
            referenced_columns: Vec::new(),
            issues,
        }
    }

    fn referenced(&self, dax: &str) -> Vec<GroundedObject> {
        let names: Vec<String> = lex(dax)
            .iter()
            .filter(|token| matches!(token.kind, TokenKind::QuotedName | TokenKind::Ident))
            .map(|token| unquote(token.text(dax)).to_lowercase())
            .collect();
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
fn as_issue(dax: &str, finding: &KqlDiagnostic) -> SqlValidationIssue {
    let (code, severity) = match (finding.code, finding.severity) {
        ("DAX004", KqlSeverity::Warning) => {
            (SqlIssueCode::UnresolvedTable, SqlIssueSeverity::Error)
        }
        ("DAX005" | "DAX006", _) => (SqlIssueCode::UnresolvedColumn, SqlIssueSeverity::Error),
        (_, KqlSeverity::Error) => (SqlIssueCode::ParseError, SqlIssueSeverity::Error),
        (_, KqlSeverity::Warning) => (SqlIssueCode::LexicalAmbiguity, SqlIssueSeverity::Warning),
        (_, KqlSeverity::Info) => (SqlIssueCode::LexicalAmbiguity, SqlIssueSeverity::Info),
    };
    SqlValidationIssue {
        identifier: dax
            .get(finding.start..finding.end)
            .filter(|text| !text.is_empty() && text.len() <= 200)
            .map(str::to_string),
        ..issue(code, severity, finding.message.clone())
    }
}

#[cfg(test)]
mod tests {
    use sqlly_ai::catalog::{CatalogColumn, CatalogObject, CatalogSource, SourceKind};

    use super::*;

    fn sales() -> CatalogObject {
        CatalogObject {
            schema: Some("Model".into()),
            name: "Sales".into(),
            kind: CatalogObjectKind::Table,
            columns: [("Amount", "double"), ("Total Sales", MEASURE_TYPE)]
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

    fn checker(objects: &[CatalogObject]) -> DaxChecker {
        let store = CatalogStore::open_in_memory().unwrap();
        store.sync(objects).unwrap();
        DaxChecker::new(&store).unwrap()
    }

    #[test]
    fn a_grounded_query_is_valid_and_names_its_table() {
        let result = checker(&[sales()]).check(
            "EVALUATE\nROW(\"a\", [Total Sales], \"b\", SUM('Sales'[Amount]))\nORDER BY [a]",
        );
        assert!(result.is_valid, "{:?}", result.issues);
        assert_eq!(result.detected_intent, SqlIntent::Select);
        assert_eq!(result.referenced_objects[0].name, "Sales");
    }

    #[test]
    fn mistakes_are_errors() {
        for (dax, code) in [
            ("", SqlIssueCode::EmptyStatement),
            ("SELECT * FROM Sales", SqlIssueCode::EmptyStatement),
            ("I cannot answer that.", SqlIssueCode::EmptyStatement),
            ("EVALUATE 'Sales", SqlIssueCode::ParseError),
            ("EVALUATE FILTER('Sales', TRUE()", SqlIssueCode::ParseError),
            (
                "EVALUATE 'Sales'; EVALUATE 'Sales'",
                SqlIssueCode::MultipleStatements,
            ),
            ("EVALUATE 'Ghosts'", SqlIssueCode::UnresolvedTable),
            (
                "EVALUATE ROW(\"a\", SUM('Sales'[Ghost]))",
                SqlIssueCode::UnresolvedColumn,
            ),
            (
                "EVALUATE ROW(\"a\", [Ghost])",
                SqlIssueCode::UnresolvedColumn,
            ),
        ] {
            let result = checker(&[sales()]).check(dax);
            assert!(!result.is_valid, "{dax}");
            assert_eq!(result.issues[0].code, code, "{dax}: {result:?}");
            let again = result.has_only_retryable_errors();
            assert_eq!(again, code != SqlIssueCode::ParseError, "{dax}");
        }
    }

    #[test]
    fn nothing_that_changes_a_model_is_valid_or_can_be_confirmed() {
        for dax in ["DROP TABLE Sales", "EVALUATE 'Sales' REFRESH 'Sales'"] {
            let result = checker(&[]).check(dax);
            assert!(!result.is_valid && !result.requires_confirmation, "{dax}");
            assert_eq!(result.detected_intent, SqlIntent::Unknown);
        }
    }

    #[test]
    fn without_a_catalog_names_are_not_called_unknown() {
        let result = checker(&[]).check("EVALUATE 'Anything'");
        assert!(result.is_valid, "{:?}", result.issues);
    }

    #[test]
    fn an_unchecked_tenant_filter_is_mentioned() {
        let tenant = TenantScopePolicy {
            disabled: false,
            ..Default::default()
        };
        let checker = checker(&[sales()]).with_tenant_scope(&tenant);
        let result = checker.check("EVALUATE 'Sales'");
        assert!(result.is_valid);
        assert_eq!(
            result.issues[0].code,
            SqlIssueCode::TenantScopeMissingPredicate
        );
    }
}
