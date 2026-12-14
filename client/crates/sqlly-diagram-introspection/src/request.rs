//! The import request, per Spec §8's `ImportRequest`, plus the checks
//! that tie the scope and the feature toggles together.

use crate::boundary::{ImportRequest, KindRule};
use crate::result::ImportDiagnostic;
use crate::scope::ScopeError;
/// An inconsistent import request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImportRequestError {
    /// The scope itself is unusable (empty lists, blank or duplicate
    /// names).
    #[error(transparent)]
    Scope(#[from] ScopeError),
}

impl ImportRequest {
    /// Checks internal consistency: scope validity, and feature toggles
    /// that do not contradict the boundary rules.
    ///
    /// Note the deliberate orthogonality: `include_views` governs views
    /// *inside* the scope, while `boundary_kinds.views` governs views
    /// *crossing* the boundary from outside it — "import in-scope views,
    /// deny external ones" is a legal, meaningful combination, so no
    /// toggle/kind pair is an error.
    pub fn validate(&self) -> Result<(), ImportRequestError> {
        self.scope.validate()?;
        Ok(())
    }

    /// A single consolidated diagnostic view of the request's boundary
    /// consequences, for the wizard's preview pane: which toggles will
    /// have no effect outside the scope because the kinds are denied.
    #[must_use]
    pub fn preview_diagnostics(&self) -> Vec<ImportDiagnostic> {
        let mut entries = Vec::new();
        if self.include_views && self.boundary_kinds.views == KindRule::Deny {
            entries.push(ImportDiagnostic::new(
                crate::result::DiagnosticSeverity::Info,
                "boundary-denied",
                "views are included in scope but denied across the boundary",
            ));
        }
        if self.include_custom_types && self.boundary_kinds.custom_types == KindRule::Deny {
            entries.push(ImportDiagnostic::new(
                crate::result::DiagnosticSeverity::Info,
                "boundary-denied",
                "custom types are included in scope but denied across the boundary",
            ));
        }
        entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::{CatalogRef, ImportScope, SchemaRef};
    use sqlly_diagram_model::Dialect;

    fn schemas_request() -> ImportRequest {
        ImportRequest::new(ImportScope::Schemas {
            catalog: CatalogRef::new(Dialect::Postgres, "shop"),
            schemas: vec![SchemaRef::new("public")],
        })
    }

    #[test]
    fn request_validation_accepts_scope_kind_orthogonality() {
        // In-scope views + denied external views is a legal combination.
        let request = schemas_request();
        assert!(request.validate().is_ok());
        // The preview notes the denied crossing.
        assert!(
            request
                .preview_diagnostics()
                .iter()
                .any(|entry| entry.code == "boundary-denied")
        );
    }

    #[test]
    fn request_validates_scope() {
        let request = ImportRequest::new(ImportScope::Entities { entities: vec![] });
        assert_eq!(
            request.validate(),
            Err(ImportRequestError::Scope(ScopeError::EmptyEntities))
        );
    }

    #[test]
    fn request_round_trips() {
        let mut request = schemas_request();
        request
            .boundary_kinds
            .set(crate::boundary::BoundaryObjectKind::View, KindRule::Allow);
        request.expansion_cap = Some(50);
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"boundary\":\"placeholder\""));
        let decoded: ImportRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, request);
    }
}
