//! AI-assisted conversion contract tests (Spec §2 F21, §13): explicit consent
//! gate, schema-only sanitization, redaction options, and static non-executing
//! proposal validation.

use std::collections::BTreeMap;

use sqlly_diagram_io::sql::{DiagnosticSeverity, SeededIds, import_ddl};
use sqlly_diagram_io::{
    AiConversionOptions, AiRedactionOptions, IoError, build_ai_conversion_request,
    validate_ai_conversion_response,
};
use sqlly_diagram_model::{
    Diagram, DiagramId, Dialect, LogicalPx, Note, NoteId, NoteStyle, Point, Rect, Rgba8, Size,
    SourceCapabilities, SourceDescriptor, SourceId,
};

fn sample_pg_diagram_with_sensitive_metadata() -> Diagram {
    let ddl = r#"
CREATE TYPE order_status AS ENUM ('draft', 'paid');
CREATE TABLE customers (
  id bigint NOT NULL,
  email character varying(255) NOT NULL DEFAULT 'anon@example.com',
  score integer NOT NULL CHECK (score >= 0),
  payload jsonb,
  CONSTRAINT customers_pkey PRIMARY KEY (id)
);
CREATE INDEX customers_active_idx ON customers (email) WHERE score > 0;
CREATE VIEW active_customers AS SELECT id, email FROM customers WHERE score > 0;
COMMENT ON TABLE customers IS 'Contains PII customer emails';
COMMENT ON COLUMN customers.email IS 'Internal support email address';
"#;
    let mut ids = SeededIds::new(uuid::Uuid::from_u128(0xF021));
    let mut diagram = import_ddl(
        ddl,
        Dialect::Postgres,
        DiagramId::from(uuid::Uuid::from_u128(0xF022)),
        "Sensitive Schema",
        &mut ids,
        None,
    )
    .diagram;

    // Attach a live connection_ref and a sticky note that must NEVER leave the client.
    let src_id = SourceId::from(uuid::Uuid::from_u128(0xF023));
    diagram.sources.insert(
        src_id,
        SourceDescriptor {
            engine: "postgres".to_string(),
            catalog: "prod_db".to_string(),
            connection_ref: Some("secret-keyring-connection-ref-42".to_string()),
            snapshot_fingerprint: [7u8; 32],
            capabilities: SourceCapabilities::default(),
        },
    );
    let note_id = NoteId::from(uuid::Uuid::from_u128(0xF024));
    diagram.notes.insert(
        note_id,
        Note {
            id: note_id,
            anchor: None,
            text: "PRIVATE_OPERATIONAL_NOTE_DO_NOT_SEND".to_string(),
            rect: Rect {
                origin: Point {
                    x: LogicalPx(0),
                    y: LogicalPx(0),
                },
                size: Size {
                    w: LogicalPx(1600),
                    h: LogicalPx(800),
                },
            },
            style: NoteStyle {
                color: Rgba8::NEUTRAL,
                font_size: LogicalPx(12 * 16),
            },
        },
    );
    diagram
        .extensions
        .insert(
            "custom.secret",
            "token",
            serde_json::json!("super-secret-token"),
        )
        .expect("insert extension");
    let _ = BTreeMap::<String, String>::new();
    diagram
}

#[test]
fn rejects_request_without_explicit_user_consent() {
    let diagram = sample_pg_diagram_with_sensitive_metadata();
    let err = build_ai_conversion_request(
        &diagram,
        Dialect::MySql,
        &AiConversionOptions {
            user_consent: false,
            redaction: AiRedactionOptions::default(),
        },
    )
    .expect_err("must reject without user consent");
    assert!(matches!(err, IoError::ConsentRequired));
}

#[test]
fn builds_schema_only_request_without_credentials_connection_refs_or_notes() {
    let diagram = sample_pg_diagram_with_sensitive_metadata();
    let req = build_ai_conversion_request(
        &diagram,
        Dialect::MySql,
        &AiConversionOptions {
            user_consent: true,
            redaction: AiRedactionOptions::default(),
        },
    )
    .expect("request built with consent");

    let serialized = serde_json::to_string(&req).expect("serialize request");
    assert!(!serialized.contains("secret-keyring-connection-ref-42"));
    assert!(!serialized.contains("PRIVATE_OPERATIONAL_NOTE_DO_NOT_SEND"));
    assert!(!serialized.contains("super-secret-token"));
    assert_eq!(req.source_dialect, Dialect::Postgres);
    assert_eq!(req.target_dialect, Dialect::MySql);
    assert!(!req.baseline_ddl.is_empty());
    assert!(!req.conversion_notes.is_empty());
}

#[test]
fn redaction_options_strip_comments_defaults_and_definitions() {
    let diagram = sample_pg_diagram_with_sensitive_metadata();

    let req = build_ai_conversion_request(
        &diagram,
        Dialect::Postgres,
        &AiConversionOptions {
            user_consent: true,
            redaction: AiRedactionOptions {
                redact_comments: true,
                redact_defaults: true,
                redact_definitions: true,
            },
        },
    )
    .expect("redacted request");

    let serialized = serde_json::to_string(&req).expect("serialize");
    assert!(!serialized.contains("Contains PII customer emails"));
    assert!(!serialized.contains("Internal support email address"));
    assert!(!serialized.contains("anon@example.com"));
    assert!(!serialized.contains("score >= 0"));
    assert!(!serialized.contains("SELECT id, email FROM customers"));
    assert!(!serialized.contains("AS ENUM ('draft', 'paid')"));
    assert!(!serialized.contains("score > 0"));

    // Baseline DDL must also reflect redactions.
    assert!(!req.baseline_ddl.contains("COMMENT ON"));
    assert!(!req.baseline_ddl.contains("anon@example.com"));
    assert!(!req.baseline_ddl.contains("SELECT id, email FROM customers"));
}

#[test]
fn validates_proposed_ddl_statically_and_gates_execution_behind_review() {
    let valid_mysql = r#"CREATE TABLE `customers` (
  `id` BIGINT NOT NULL,
  `email` VARCHAR(255) NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB;"#;

    let mut proposal = validate_ai_conversion_response(valid_mysql, Dialect::MySql);
    assert!(proposal.parse_ok, "diagnostics: {:?}", proposal.diagnostics);
    assert!(!proposal.reviewed, "must start unreviewed");
    assert!(
        !proposal.executable,
        "must never be executable before review"
    );
    assert_eq!(proposal.parsed_diagram.entities.len(), 1);

    proposal.mark_reviewed();
    assert!(proposal.reviewed);
    assert!(proposal.executable);
}

#[test]
fn invalid_or_empty_ai_proposal_stays_non_executable_even_after_review() {
    let mut empty = validate_ai_conversion_response("   ", Dialect::Postgres);
    assert!(!empty.parse_ok);
    assert!(!empty.reviewed);
    assert!(!empty.executable);
    assert!(
        empty
            .diagnostics
            .iter()
            .any(|d| d.code == "ai_empty_proposal" && d.severity == DiagnosticSeverity::Error)
    );
    empty.mark_reviewed();
    assert!(empty.reviewed);
    assert!(
        !empty.executable,
        "failed proposal must never become executable"
    );

    let mut broken = validate_ai_conversion_response("CREATE TABLE ??? (", Dialect::Postgres);
    assert!(!broken.parse_ok);
    assert!(!broken.executable);
    assert!(
        broken
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error)
    );
    broken.mark_reviewed();
    assert!(!broken.executable);
}
