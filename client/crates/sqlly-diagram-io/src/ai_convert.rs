//! AI-assisted cross-dialect conversion contract (Spec §2 F21, §13).
//!
//! Enforces the safety and privacy boundaries for outbound AI conversion
//! requests and inbound AI-proposed DDL:
//!
//! - Outbound requests require explicit `user_consent == true` (rejected with
//!   [`IoError::ConsentRequired`] otherwise).
//! - Outbound payloads are strictly schema-only: no credentials, no
//!   `connection_ref`, no `SourceDescriptor`, no `PersonalView`, no sticky
//!   notes, and no row data.
//! - Callers may additionally redact comments, default expressions, and
//!   view/check/index/type definitions via [`AiRedactionOptions`].
//! - Inbound DDL proposals are parsed statically via [`import_ddl`] — never
//!   executed — and always return `reviewed = false` and `executable = false`
//!   until a human explicitly reviews them.

use serde::{Deserialize, Serialize};
use sqlly_diagram_model::{
    ConstraintKind, CustomTypeKind, DefaultExpr, Diagram, DiagramId, Dialect, EntityKind,
    ExtensionBag,
};

use crate::sql::{DdlDiagnostic, DiagnosticSeverity, SeededIds, emit_ddl, import_ddl};
use crate::{IoError, sanitize_portable_diagram};

/// Fixed deterministic namespace for parsing AI proposals without RNG.
const AI_PROPOSAL_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x51A1_C047_E851_0001_8000_0000_0000_0001);

/// Controls which potentially sensitive schema metadata fields are stripped
/// from outbound AI conversion requests (Spec §13).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiRedactionOptions {
    /// Strip schema, entity, and column comments.
    pub redact_comments: bool,
    /// Strip column default literals and expressions.
    pub redact_defaults: bool,
    /// Strip view SQL definitions, CHECK constraint expressions, index
    /// expressions/predicates, and custom-type definitions.
    pub redact_definitions: bool,
}

/// Options governing [`build_ai_conversion_request`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AiConversionOptions {
    /// Explicit opt-in consent from the user. Must be `true`; `false` is
    /// rejected with [`IoError::ConsentRequired`].
    pub user_consent: bool,
    /// Optional metadata redaction flags.
    pub redaction: AiRedactionOptions,
}

/// Schema-only outbound request prepared for an AI dialect-conversion assistant.
///
/// Contains zero credentials, zero `connection_ref` values, zero personal
/// views, zero user notes, and zero table data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiConversionRequest {
    /// Source diagram dialect.
    pub source_dialect: Dialect,
    /// Target dialect requested for conversion.
    pub target_dialect: Dialect,
    /// Deterministic baseline DDL emitted for `target_dialect` from the
    /// sanitized and redacted schema.
    pub baseline_ddl: String,
    /// Structured schema-only representation for prompt context.
    pub schema_payload: AiSchemaPayload,
    /// Actionable notes from the deterministic baseline conversion pass.
    pub conversion_notes: Vec<String>,
    /// Redaction settings applied when building this request.
    pub redaction: AiRedactionOptions,
}

/// Structured, schema-only projection of a [`Diagram`] safe for outbound AI
/// conversion prompts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSchemaPayload {
    /// Source dialect.
    pub source_dialect: Dialect,
    /// Target dialect.
    pub target_dialect: Dialect,
    /// Schema names (sorted).
    pub schemas: Vec<AiSchemaSummary>,
    /// Entities (tables/views, sorted by `(schema, name)`).
    pub entities: Vec<AiEntitySummary>,
    /// User-defined types (sorted by `(schema, name)`).
    pub custom_types: Vec<AiCustomTypeSummary>,
}

/// Schema-only summary of a database schema.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSchemaSummary {
    /// Schema name.
    pub name: String,
    /// Optional comment (`None` when `redact_comments` is set).
    pub comment: Option<String>,
}

/// Schema-only summary of a table or view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiEntitySummary {
    /// Owning schema name.
    pub schema: String,
    /// Entity name.
    pub name: String,
    /// `"table"`, `"view"`, `"materialized_view"`, or `"external_placeholder"`.
    pub kind: String,
    /// Columns in declared ordinal order.
    pub columns: Vec<AiColumnSummary>,
    /// Constraints declared on this entity.
    pub constraints: Vec<AiConstraintSummary>,
    /// Secondary indexes declared on this entity.
    pub indexes: Vec<AiIndexSummary>,
    /// Optional comment (`None` when `redact_comments` is set).
    pub comment: Option<String>,
    /// Optional view SQL definition (`None` when `redact_definitions` is set).
    pub definition: Option<String>,
}

/// Schema-only summary of a column.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiColumnSummary {
    /// Column name.
    pub name: String,
    /// Canonical normalized type name.
    pub normalized_type: String,
    /// Vendor raw type spelling.
    pub raw_type: String,
    /// Optional length parameter.
    pub length: Option<u32>,
    /// Optional precision parameter.
    pub precision: Option<u32>,
    /// Optional scale parameter.
    pub scale: Option<i32>,
    /// Whether the column allows NULL.
    pub nullable: bool,
    /// Optional default text (`None` when `redact_defaults` is set).
    pub default: Option<String>,
    /// Optional comment (`None` when `redact_comments` is set).
    pub comment: Option<String>,
}

/// Schema-only summary of a constraint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiConstraintSummary {
    /// Constraint kind (`"primary_key"`, `"unique"`, `"check"`, `"foreign_key"`).
    pub kind: String,
    /// Optional constraint name.
    pub name: Option<String>,
    /// Column names in declared order.
    pub columns: Vec<String>,
    /// Referenced target (`"schema.table"` or `"table"`) for foreign keys.
    pub references_entity: Option<String>,
    /// Referenced column names for foreign keys.
    pub references_columns: Vec<String>,
    /// Optional CHECK expression (`None` when `redact_definitions` is set).
    pub expression: Option<String>,
}

/// Schema-only summary of an index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiIndexSummary {
    /// Index name.
    pub name: String,
    /// Whether the index enforces uniqueness.
    pub unique: bool,
    /// Optional index method (e.g. `btree`, `gin`).
    pub method: Option<String>,
    /// Key column names or expressions (expressions omitted when `redact_definitions` is set).
    pub keys: Vec<String>,
    /// Optional partial-index predicate (`None` when `redact_definitions` is set).
    pub predicate: Option<String>,
}

/// Schema-only summary of a user-defined type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiCustomTypeSummary {
    /// Owning schema name, if any.
    pub schema: Option<String>,
    /// Type name.
    pub name: String,
    /// `"enum"`, `"domain"`, `"composite"`, or `"opaque"`.
    pub kind: String,
    /// Optional type definition (`None` when `redact_definitions` is set).
    pub definition: Option<String>,
}

/// Builds a sanitized, schema-only [`AiConversionRequest`] for converting
/// `diagram` to `target_dialect`.
///
/// Rejects immediately with [`IoError::ConsentRequired`] if
/// `!options.user_consent`.
pub fn build_ai_conversion_request(
    diagram: &Diagram,
    target_dialect: Dialect,
    options: &AiConversionOptions,
) -> Result<AiConversionRequest, IoError> {
    if !options.user_consent {
        return Err(IoError::ConsentRequired);
    }

    // 1. Strip all connection references, sources, notes, areas, and vendor
    //    extensions so nothing outside pure schema structure can leak.
    let mut sanitized = sanitize_portable_diagram(diagram);
    sanitized.sources.clear();
    sanitized.notes.clear();
    sanitized.areas.clear();
    sanitized.extensions = ExtensionBag::default();
    for entity in sanitized.entities.values_mut() {
        entity.source_identity = None;
    }
    for schema in sanitized.schemas.values_mut() {
        schema.source = None;
    }

    // 2. Apply explicit redaction options per Spec §13.
    apply_redactions(&mut sanitized, options.redaction);

    // 3. Emit deterministic baseline DDL from the sanitized & redacted model.
    let baseline = emit_ddl(&sanitized, target_dialect);

    let mut conversion_notes: Vec<String> = baseline
        .conversion_report
        .items
        .iter()
        .filter(|item| item.severity >= DiagnosticSeverity::Warning)
        .map(|item| match &item.column {
            Some(col) => format!(
                "{}.{}: {} -> {} ({})",
                item.entity, col, item.source_type, item.target_type, item.message
            ),
            None => format!(
                "{}: {} -> {} ({})",
                item.entity, item.source_type, item.target_type, item.message
            ),
        })
        .collect();
    for diag in &baseline.diagnostics {
        if diag.severity >= DiagnosticSeverity::Warning {
            conversion_notes.push(format!("[{}] {}", diag.code, diag.message));
        }
    }

    let schema_payload = build_schema_payload(&sanitized, target_dialect);

    Ok(AiConversionRequest {
        source_dialect: diagram.dialect,
        target_dialect,
        baseline_ddl: baseline.sql,
        schema_payload,
        conversion_notes,
        redaction: options.redaction,
    })
}

fn apply_redactions(diagram: &mut Diagram, redaction: AiRedactionOptions) {
    if redaction.redact_comments {
        for schema in diagram.schemas.values_mut() {
            schema.comment = None;
        }
        for entity in diagram.entities.values_mut() {
            entity.comment = None;
            for column in entity.column_data.values_mut() {
                column.comment = None;
            }
        }
    }

    if redaction.redact_defaults {
        for entity in diagram.entities.values_mut() {
            for column in entity.column_data.values_mut() {
                column.default = None;
            }
        }
    }

    if redaction.redact_definitions {
        for entity in diagram.entities.values_mut() {
            entity.definition = None;
            for constraint in entity.constraints.values_mut() {
                constraint.expression = None;
            }
            for index in entity.indexes.values_mut() {
                index.predicate = None;
                for key in &mut index.keys {
                    key.expression = None;
                }
            }
        }
        for ty in diagram.custom_types.values_mut() {
            ty.definition = None;
        }
    }
}

fn build_schema_payload(diagram: &Diagram, target_dialect: Dialect) -> AiSchemaPayload {
    let mut schemas: Vec<AiSchemaSummary> = diagram
        .schemas
        .values()
        .map(|s| AiSchemaSummary {
            name: s.name.clone(),
            comment: s.comment.clone(),
        })
        .collect();
    schemas.sort_by(|a, b| a.name.cmp(&b.name));

    let mut entities: Vec<AiEntitySummary> = diagram
        .entities
        .values()
        .map(|entity| {
            let schema_name = diagram
                .schemas
                .get(&entity.schema)
                .map(|s| s.name.clone())
                .unwrap_or_default();

            let columns = diagram
                .columns_in_order(entity)
                .into_iter()
                .map(|col| AiColumnSummary {
                    name: col.name.clone(),
                    normalized_type: col.normalized_type.clone(),
                    raw_type: col.raw_type.clone(),
                    length: col.length,
                    precision: col.precision,
                    scale: col.scale,
                    nullable: col.nullable,
                    default: col.default.as_ref().map(|d| match d {
                        DefaultExpr::Literal(s) | DefaultExpr::Expression(s) => s.clone(),
                    }),
                    comment: col.comment.clone(),
                })
                .collect();

            let mut constraints: Vec<AiConstraintSummary> = entity
                .constraints
                .values()
                .map(|c| {
                    let cols = c
                        .columns
                        .iter()
                        .filter_map(|id| entity.column_data.get(id).map(|col| col.name.clone()))
                        .collect();
                    let (kind, references_entity, references_columns) = match &c.kind {
                        ConstraintKind::PrimaryKey => ("primary_key".to_string(), None, Vec::new()),
                        ConstraintKind::Unique => ("unique".to_string(), None, Vec::new()),
                        ConstraintKind::Check => ("check".to_string(), None, Vec::new()),
                        ConstraintKind::ForeignKey {
                            ref_entity,
                            ref_columns,
                            ..
                        } => {
                            let target = diagram.entity(*ref_entity);
                            let target_name = target.map(|target| {
                                let ts = diagram
                                    .schemas
                                    .get(&target.schema)
                                    .map(|s| s.name.as_str())
                                    .unwrap_or("");
                                if ts.is_empty() {
                                    target.name.clone()
                                } else {
                                    format!("{ts}.{}", target.name)
                                }
                            });
                            let target_cols = ref_columns
                                .iter()
                                .filter_map(|id| {
                                    target
                                        .and_then(|t| t.column_data.get(id))
                                        .map(|col| col.name.clone())
                                })
                                .collect();
                            ("foreign_key".to_string(), target_name, target_cols)
                        }
                    };
                    AiConstraintSummary {
                        kind,
                        name: c.name.clone(),
                        columns: cols,
                        references_entity,
                        references_columns,
                        expression: c.expression.clone(),
                    }
                })
                .collect();
            constraints.sort_by(|a, b| {
                (&a.kind, &a.name, &a.columns).cmp(&(&b.kind, &b.name, &b.columns))
            });

            let mut indexes: Vec<AiIndexSummary> = entity
                .indexes
                .values()
                .map(|idx| {
                    let keys = idx
                        .keys
                        .iter()
                        .filter_map(|k| match (&k.column, &k.expression) {
                            (Some(id), _) => entity.column_data.get(id).map(|col| col.name.clone()),
                            (None, Some(expr)) => Some(expr.clone()),
                            (None, None) => None,
                        })
                        .collect();
                    AiIndexSummary {
                        name: idx.name.clone(),
                        unique: idx.unique,
                        method: idx.method.clone(),
                        keys,
                        predicate: idx.predicate.clone(),
                    }
                })
                .collect();
            indexes.sort_by(|a, b| a.name.cmp(&b.name));

            AiEntitySummary {
                schema: schema_name,
                name: entity.name.clone(),
                kind: match entity.kind {
                    EntityKind::Table => "table",
                    EntityKind::View => "view",
                    EntityKind::MaterializedView => "materialized_view",
                    EntityKind::ExternalPlaceholder => "external_placeholder",
                }
                .to_string(),
                columns,
                constraints,
                indexes,
                comment: entity.comment.clone(),
                definition: entity.definition.clone(),
            }
        })
        .collect();
    entities.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));

    let mut custom_types: Vec<AiCustomTypeSummary> = diagram
        .custom_types
        .values()
        .map(|ty| AiCustomTypeSummary {
            schema: ty
                .schema
                .and_then(|id| diagram.schemas.get(&id))
                .map(|s| s.name.clone()),
            name: ty.name.clone(),
            kind: match ty.kind {
                CustomTypeKind::Enum => "enum",
                CustomTypeKind::Domain => "domain",
                CustomTypeKind::Composite => "composite",
                CustomTypeKind::Opaque => "opaque",
            }
            .to_string(),
            definition: ty.definition.clone(),
        })
        .collect();
    custom_types.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));

    AiSchemaPayload {
        source_dialect: diagram.dialect,
        target_dialect,
        schemas,
        entities,
        custom_types,
    }
}

/// Validated (but never executed) AI-proposed DDL conversion result.
///
/// `reviewed` and `executable` are always `false` when produced by
/// [`validate_ai_conversion_response`].
#[derive(Clone, Debug)]
pub struct AiConversionProposal {
    /// Target dialect the proposed DDL was parsed against.
    pub target_dialect: Dialect,
    /// Raw proposed DDL returned by the AI assistant.
    pub proposed_ddl: String,
    /// Canonical diagram parsed statically from `proposed_ddl`.
    pub parsed_diagram: Diagram,
    /// Parser and model-validation diagnostics.
    pub diagnostics: Vec<DdlDiagnostic>,
    /// True when parsing and model validation produced no error-severity
    /// diagnostics and no unparsed opaque statements.
    pub parse_ok: bool,
    /// Whether a human has explicitly reviewed this proposal.
    pub reviewed: bool,
    /// Whether this proposal is eligible for execution (always `false` until
    /// explicitly reviewed and `parse_ok`).
    pub executable: bool,
}

impl AiConversionProposal {
    /// Marks this proposal as explicitly reviewed by the user, unlocking
    /// `executable` only if static validation succeeded (`parse_ok`).
    pub fn mark_reviewed(&mut self) {
        self.reviewed = true;
        self.executable = self.parse_ok;
    }
}

/// Statically validates an AI-proposed DDL script for `target_dialect` using
/// [`import_ddl`].
///
/// Never executes SQL. Always returns `reviewed = false` and
/// `executable = false` so callers must present the proposal and its
/// diagnostics for explicit user review before anything can run.
#[must_use]
pub fn validate_ai_conversion_response(
    proposed_ddl: &str,
    target_dialect: Dialect,
) -> AiConversionProposal {
    let mut ids = SeededIds::new(AI_PROPOSAL_NAMESPACE);
    let diagram_id = DiagramId::from(AI_PROPOSAL_NAMESPACE);

    if proposed_ddl.trim().is_empty() {
        let diag = DdlDiagnostic::new(
            DiagnosticSeverity::Error,
            "ai_empty_proposal",
            "AI conversion response contained no SQL DDL statements",
            0,
            0,
        );
        return AiConversionProposal {
            target_dialect,
            proposed_ddl: proposed_ddl.to_string(),
            parsed_diagram: Diagram::new(diagram_id, "AI Conversion Proposal", target_dialect),
            diagnostics: vec![diag],
            parse_ok: false,
            reviewed: false,
            executable: false,
        };
    }

    let imported = import_ddl(
        proposed_ddl,
        target_dialect,
        diagram_id,
        "AI Conversion Proposal",
        &mut ids,
        None,
    );

    let mut diagnostics = imported.diagnostics;

    // Also run canonical model validation so structural errors (e.g. broken
    // FK arity, duplicate names) are surfaced before review.
    for finding in sqlly_diagram_model::validation::validate(&imported.diagram) {
        if finding.severity == sqlly_diagram_model::validation::Severity::Error {
            diagnostics.push(DdlDiagnostic::new(
                DiagnosticSeverity::Error,
                "ai_model_validation",
                format!("[{}] {}", finding.code, finding.message),
                0,
                0,
            ));
        }
    }

    let has_errors = diagnostics
        .iter()
        .any(|d| d.severity == DiagnosticSeverity::Error);
    let parse_ok = !has_errors && imported.opaque_statements.is_empty();

    AiConversionProposal {
        target_dialect,
        proposed_ddl: proposed_ddl.to_string(),
        parsed_diagram: imported.diagram,
        diagnostics,
        parse_ok,
        reviewed: false,
        executable: false,
    }
}
