//! Boundary policy enforcement: reference decisions, kind rules, caps and
//! the diagnostics that go with them.

use sqlly_diagram_introspection::{
    BoundaryKinds, BoundaryObjectKind, BoundaryPolicy, BoundaryReference, CatalogRef,
    ImportRequest, KindRule, QualifiedEntityRef, ReferenceDecision, boundary_diagnostics,
    decide_kind, decide_reference, placeholder_for, resolve_references,
};
use sqlly_diagram_model::Dialect;

fn request(policy: BoundaryPolicy) -> ImportRequest {
    let mut request = ImportRequest::new(sqlly_diagram_introspection::ImportScope::Database {
        catalog: CatalogRef::new(Dialect::Postgres, "shop"),
    });
    request.boundary = policy;
    request
}

fn direct(schema: &str, name: &str) -> BoundaryReference {
    BoundaryReference::direct(QualifiedEntityRef::new(Some(schema.to_owned()), name))
}

#[test]
fn every_reference_kind_is_denied_by_default() {
    let kinds = BoundaryKinds::default();
    for kind in [
        BoundaryObjectKind::View,
        BoundaryObjectKind::Procedure,
        BoundaryObjectKind::Function,
        BoundaryObjectKind::Trigger,
        BoundaryObjectKind::Sequence,
        BoundaryObjectKind::Extension,
        BoundaryObjectKind::CustomType,
    ] {
        assert_eq!(
            kinds.rule(kind),
            KindRule::Deny,
            "{kind:?} must default to Deny"
        );
        assert_eq!(
            decide_kind(&request(BoundaryPolicy::Placeholder), kind),
            KindRule::Deny
        );
    }
    // Never implicit: allowing is an explicit act.
    let mut allowed_request = request(BoundaryPolicy::Placeholder);
    allowed_request
        .boundary_kinds
        .set(BoundaryObjectKind::Procedure, KindRule::Allow);
    assert_eq!(
        decide_kind(&allowed_request, BoundaryObjectKind::Procedure),
        KindRule::Allow
    );
    let mut allowed = BoundaryKinds::default();
    allowed.set(BoundaryObjectKind::Procedure, KindRule::Allow);
    assert_eq!(allowed.procedures, KindRule::Allow);
    assert_eq!(allowed.views, KindRule::Deny);
}

#[test]
fn omit_policy_drops_every_reference() {
    let request = request(BoundaryPolicy::Omit);
    assert_eq!(
        decide_reference(&request, &direct("billing", "invoices"), 0),
        ReferenceDecision::Omit
    );
    let deep = BoundaryReference::through(
        QualifiedEntityRef::new(Some("billing".to_owned()), "invoices"),
        vec!["public.orders".to_owned(), "public.customers".to_owned()],
    );
    assert_eq!(
        decide_reference(&request, &deep, 0),
        ReferenceDecision::Omit
    );
}

#[test]
fn placeholder_policy_is_the_default() {
    assert_eq!(BoundaryPolicy::default(), BoundaryPolicy::Placeholder);
    let request = request(BoundaryPolicy::Placeholder);
    assert_eq!(
        decide_reference(&request, &direct("billing", "invoices"), 0),
        ReferenceDecision::Placeholder
    );
}

#[test]
fn one_hop_expands_direct_references_only() {
    let request = request(BoundaryPolicy::IncludeOneHop);
    assert_eq!(
        decide_reference(&request, &direct("billing", "invoices"), 0),
        ReferenceDecision::Expand
    );
    let one_hop = BoundaryReference::through(
        QualifiedEntityRef::new(Some("billing".to_owned()), "invoices"),
        vec!["public.orders".to_owned()],
    );
    assert_eq!(
        decide_reference(&request, &one_hop, 0),
        ReferenceDecision::Expand
    );
    let two_hops = BoundaryReference::through(
        QualifiedEntityRef::new(Some("billing".to_owned()), "invoices"),
        vec!["public.orders".to_owned(), "public.customers".to_owned()],
    );
    assert_eq!(
        decide_reference(&request, &two_hops, 0),
        ReferenceDecision::Placeholder
    );
}

#[test]
fn transitive_expansion_expands_but_respects_the_cap() {
    let mut request = request(BoundaryPolicy::IncludeTransitive);
    request.expansion_cap = Some(2);
    assert_eq!(
        decide_reference(&request, &direct("a", "a1"), 0),
        ReferenceDecision::Expand
    );
    assert_eq!(
        decide_reference(&request, &direct("a", "a2"), 1),
        ReferenceDecision::Expand
    );
    // Cap reached: the next reference becomes a placeholder so the result
    // stays closed.
    assert_eq!(
        decide_reference(&request, &direct("a", "a3"), 2),
        ReferenceDecision::Placeholder
    );

    // No cap: everything expands.
    request.expansion_cap = None;
    assert_eq!(
        decide_reference(&request, &direct("a", "a9"), 500),
        ReferenceDecision::Expand
    );
}

#[test]
fn batch_resolution_applies_the_cap_in_target_order() {
    let mut request = request(BoundaryPolicy::IncludeTransitive);
    request.expansion_cap = Some(2);
    let references = vec![
        direct("zzz", "last"),
        direct("aaa", "first"),
        direct("mmm", "middle"),
        direct("bbb", "second"),
    ];
    let decisions = resolve_references(&request, &references);
    // Sorted by target: aaa (expand), bbb (expand), mmm (capped), zzz
    // (capped) — regardless of input order.
    let expanded: Vec<&str> = decisions
        .iter()
        .filter(|(_, _, decision)| *decision == ReferenceDecision::Expand)
        .map(|(_, reference, _)| reference.target.name.as_str())
        .collect();
    assert_eq!(expanded, vec!["first", "second"]);

    let diagnostics = boundary_diagnostics(&request, &decisions);
    let capped: Vec<&str> = diagnostics
        .entries
        .iter()
        .filter(|entry| entry.code == "boundary-capped")
        .filter_map(|entry| entry.object.as_deref())
        .collect();
    assert_eq!(capped, vec!["mmm.middle", "zzz.last"]);
}

#[test]
fn placeholders_carry_their_justification_and_hop() {
    let reference = BoundaryReference::through(
        QualifiedEntityRef::new(Some("billing".to_owned()), "invoices"),
        vec!["public.orders".to_owned(), "public.customers".to_owned()],
    );
    let placeholder = placeholder_for(&reference, "public.customers", [9u8; 32]);
    assert_eq!(placeholder.qualified_name(), "billing.invoices");
    assert_eq!(placeholder.hop, 2);
    assert_eq!(placeholder.referenced_by, vec!["public.customers"]);
    assert_eq!(placeholder.provenance.fingerprint, [9u8; 32]);
}

#[test]
fn request_round_trips_with_all_spec_fields() {
    let mut request = request(BoundaryPolicy::IncludeOneHop);
    request.include_views = false;
    request.include_indexes = false;
    request.include_custom_types = false;
    request.expansion_cap = Some(10);
    let encoded = serde_json::to_string(&request).unwrap();
    assert!(encoded.contains("include_one_hop"));
    assert!(encoded.contains("boundary_kinds"));
    let decoded: ImportRequest = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, request);
    // And a spec-shaped minimal JSON decodes (new fields default).
    let minimal = r#"{
        "scope": { "database": { "catalog": {
            "dialect": "sqlite", "catalog": "app.db", "connection_ref": null
        }}},
        "boundary": "placeholder",
        "include_views": true,
        "include_indexes": true,
        "include_custom_types": true
    }"#;
    let decoded: ImportRequest = serde_json::from_str(minimal).unwrap();
    assert_eq!(decoded.boundary, BoundaryPolicy::Placeholder);
    assert_eq!(decoded.expansion_cap, None);
    assert_eq!(decoded.boundary_kinds.views, KindRule::Deny);
}
