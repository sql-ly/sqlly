//! The import request and its boundary rules.
//!
//! Spec §8 defines `ImportRequest` and the four-variant `BoundaryPolicy`
//! that decides how far foreign-key endpoints outside the scope may pull
//! in tables. On top of that enum this crate keeps *which object kinds*
//! may cross the boundary at all — views, procedures, functions, triggers,
//! sequences, extensions — as explicit allow/deny rules with a
//! default-deny [`BoundaryKinds`]. Nothing crosses implicitly: a provider
//! that discovers a denied kind reports it with a diagnostic instead of
//! including it.

use serde::{Deserialize, Serialize};

use crate::dto::ImportedPlaceholder;
use crate::result::{ImportDiagnostic, ImportDiagnostics};
use crate::scope::{ImportScope, QualifiedEntityRef};

/// The request a provider executes: scope, boundary rules and feature
/// toggles. Field names follow Spec §8 verbatim; `boundary_kinds` and
/// `expansion_cap` are this crate's explicit encoding of the spec's
/// "boundary: views, procedures, extensions" and "cap expansion" wording.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRequest {
    /// What part of the catalog to read.
    pub scope: ImportScope,
    /// How far foreign-key endpoints outside the scope may pull in tables.
    pub boundary: BoundaryPolicy,
    /// Which object kinds may cross the scope boundary at all.
    /// Explicit allow/deny — the default denies everything.
    #[serde(default)]
    pub boundary_kinds: BoundaryKinds,
    /// Import views found in the scope (as view entities).
    pub include_views: bool,
    /// Import secondary indexes.
    pub include_indexes: bool,
    /// Import user-defined types.
    pub include_custom_types: bool,
    /// Upper bound on tables pulled in by boundary expansion, when set.
    /// Spec §8 step 3: "show resulting count and cap expansion".
    #[serde(default)]
    pub expansion_cap: Option<u32>,
}

impl ImportRequest {
    /// A request with the spec's defaults: the given scope, placeholder
    /// boundary, all kinds denied, views/indexes/types included, no cap.
    #[must_use]
    pub fn new(scope: ImportScope) -> Self {
        Self {
            scope,
            boundary: BoundaryPolicy::default(),
            boundary_kinds: BoundaryKinds::default(),
            include_views: true,
            include_indexes: true,
            include_custom_types: true,
            expansion_cap: None,
        }
    }
}

/// How far out-of-scope references may pull in tables, per Spec §8.
///
/// Defaults to [`BoundaryPolicy::Placeholder`]: "Default to placeholders
/// for external FK endpoints, with clear missing-schema labels and
/// expand/import action" (Spec §8 step 3).
#[derive(
    Copy, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryPolicy {
    /// Drop the reference; the FK edge is not drawn.
    Omit,
    /// Materialize an external placeholder entity for the endpoint.
    #[default]
    Placeholder,
    /// Import directly referenced tables (one hop of expansion).
    IncludeOneHop,
    /// Import referenced tables and their references, transitively,
    /// bounded by [`ImportRequest::expansion_cap`] when set.
    IncludeTransitive,
}

/// An object kind that can be discovered outside (or alongside) the
/// selected scope.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryObjectKind {
    /// Views, plain or materialized.
    View,
    /// Stored procedures.
    Procedure,
    /// Scalar/table/aggregate functions.
    Function,
    /// Triggers.
    Trigger,
    /// Sequences.
    Sequence,
    /// Engine extensions (Postgres extensions, SQL Server assemblies…).
    Extension,
    /// User-defined types.
    CustomType,
}

impl BoundaryObjectKind {
    /// Human label for messages.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            BoundaryObjectKind::View => "view",
            BoundaryObjectKind::Procedure => "procedure",
            BoundaryObjectKind::Function => "function",
            BoundaryObjectKind::Trigger => "trigger",
            BoundaryObjectKind::Sequence => "sequence",
            BoundaryObjectKind::Extension => "extension",
            BoundaryObjectKind::CustomType => "custom type",
        }
    }
}

/// Allow/deny for one object kind. There is no implicit default to hide
/// behind: [`BoundaryKinds::default`] denies every kind, and the request
/// must name what it wants.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KindRule {
    /// The kind may not cross the boundary: never fetched, never included;
    /// discoveries are reported as `boundary-denied` diagnostics.
    Deny,
    /// The kind may be fetched when the provider finds it.
    Allow,
}

/// Explicit allow/deny per object kind — the whole boundary decision for
/// kinds. Default: every kind denied.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct BoundaryKinds {
    /// Views (plain and materialized).
    pub views: KindRule,
    /// Stored procedures.
    pub procedures: KindRule,
    /// Functions.
    pub functions: KindRule,
    /// Triggers.
    pub triggers: KindRule,
    /// Sequences.
    pub sequences: KindRule,
    /// Engine extensions.
    pub extensions: KindRule,
    /// User-defined types (gated separately from
    /// [`ImportRequest::include_custom_types`], which toggles in-scope
    /// types; this rule governs types referenced from outside the scope).
    pub custom_types: KindRule,
}

impl Default for BoundaryKinds {
    fn default() -> Self {
        // Never implicit: everything denied until the request allows it.
        Self {
            views: KindRule::Deny,
            procedures: KindRule::Deny,
            functions: KindRule::Deny,
            triggers: KindRule::Deny,
            sequences: KindRule::Deny,
            extensions: KindRule::Deny,
            custom_types: KindRule::Deny,
        }
    }
}

impl BoundaryKinds {
    /// The rule for one kind.
    #[must_use]
    pub const fn rule(&self, kind: BoundaryObjectKind) -> KindRule {
        match kind {
            BoundaryObjectKind::View => self.views,
            BoundaryObjectKind::Procedure => self.procedures,
            BoundaryObjectKind::Function => self.functions,
            BoundaryObjectKind::Trigger => self.triggers,
            BoundaryObjectKind::Sequence => self.sequences,
            BoundaryObjectKind::Extension => self.extensions,
            BoundaryObjectKind::CustomType => self.custom_types,
        }
    }

    /// Sets the rule for one kind.
    pub fn set(&mut self, kind: BoundaryObjectKind, rule: KindRule) {
        match kind {
            BoundaryObjectKind::View => self.views = rule,
            BoundaryObjectKind::Procedure => self.procedures = rule,
            BoundaryObjectKind::Function => self.functions = rule,
            BoundaryObjectKind::Trigger => self.triggers = rule,
            BoundaryObjectKind::Sequence => self.sequences = rule,
            BoundaryObjectKind::Extension => self.extensions = rule,
            BoundaryObjectKind::CustomType => self.custom_types = rule,
        }
    }

    /// Allows every kind (used by "import everything the engine shows"
    /// wizards; still explicit).
    #[must_use]
    pub fn allow_all() -> Self {
        let mut kinds = Self::default();
        for kind in [
            BoundaryObjectKind::View,
            BoundaryObjectKind::Procedure,
            BoundaryObjectKind::Function,
            BoundaryObjectKind::Trigger,
            BoundaryObjectKind::Sequence,
            BoundaryObjectKind::Extension,
            BoundaryObjectKind::CustomType,
        ] {
            kinds.set(kind, KindRule::Allow);
        }
        kinds
    }
}

/// An out-of-scope object a provider discovered through a reference.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BoundaryReference {
    /// The referenced object.
    pub target: QualifiedEntityRef,
    /// How the reference was discovered: the path of qualified names from
    /// an in-scope object to this one. Empty when the referencing object
    /// is itself in scope (a direct hop), one entry when reached through
    /// one expanded table, and so on.
    pub via: Vec<String>,
}

impl BoundaryReference {
    /// A directly referenced object (no intermediate hops).
    #[must_use]
    pub fn direct(target: QualifiedEntityRef) -> Self {
        Self {
            target,
            via: Vec::new(),
        }
    }

    /// A reference reached through `via` (the qualified names of the
    /// intermediate objects, in walk order).
    #[must_use]
    pub fn through(target: QualifiedEntityRef, via: Vec<String>) -> Self {
        Self { target, via }
    }

    /// How many expansion hops deep this reference sits (0 = direct).
    #[must_use]
    pub fn depth(&self) -> u32 {
        self.via.len().min(u32::MAX as usize) as u32
    }
}

/// What a boundary decision tells the provider to do with a reference.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceDecision {
    /// Import the referenced table as part of the expansion.
    Expand,
    /// Do not import; the caller materializes an
    /// [`crate::dto::ImportedPlaceholder`] instead.
    Placeholder,
    /// Drop the reference (and record a `boundary-omitted` diagnostic via
    /// [`ImportDiagnostic::boundary_omitted`]).
    Omit,
}

/// Decides what one out-of-scope reference becomes under `request`.
///
/// One-hop expansion covers direct references (`via` empty or a single
/// hop); transitive expansion covers any depth until
/// `expanded_so_far` reaches the request's cap, after which the reference
/// becomes a placeholder (so a capped run still produces a valid, closed
/// result).
#[must_use]
pub fn decide_reference(
    request: &ImportRequest,
    reference: &BoundaryReference,
    expanded_so_far: u32,
) -> ReferenceDecision {
    match request.boundary {
        BoundaryPolicy::Omit => ReferenceDecision::Omit,
        BoundaryPolicy::Placeholder => ReferenceDecision::Placeholder,
        BoundaryPolicy::IncludeOneHop => {
            if reference.depth() <= 1 {
                ReferenceDecision::Expand
            } else {
                ReferenceDecision::Placeholder
            }
        }
        BoundaryPolicy::IncludeTransitive => match request.expansion_cap {
            Some(cap) if expanded_so_far >= cap => ReferenceDecision::Placeholder,
            _ => ReferenceDecision::Expand,
        },
    }
}

/// Decides a batch of references deterministically: references are sorted
/// by qualified target name first, so a cap always cuts the same objects
/// regardless of discovery order. Returns decisions in the sorted order,
/// paired with their input index.
#[must_use]
pub fn resolve_references(
    request: &ImportRequest,
    references: &[BoundaryReference],
) -> Vec<(usize, BoundaryReference, ReferenceDecision)> {
    let mut order: Vec<usize> = (0..references.len()).collect();
    order.sort_by(|&a, &b| references[a].target.cmp(&references[b].target));
    let mut expanded = 0u32;
    order
        .into_iter()
        .map(|index| {
            let decision = decide_reference(request, &references[index], expanded);
            if decision == ReferenceDecision::Expand {
                expanded = expanded.saturating_add(1);
            }
            (index, references[index].clone(), decision)
        })
        .collect()
}

/// Decides whether a discovered object kind may cross the boundary.
/// Denied kinds are never fetched; providers attach
/// [`ImportDiagnostic::boundary_denied`] for each discovery they drop.
#[must_use]
pub const fn decide_kind(request: &ImportRequest, kind: BoundaryObjectKind) -> KindRule {
    request.boundary_kinds.rule(kind)
}

/// Convenience: builds the placeholder a `Placeholder` decision calls for,
/// with `referenced_by` naming the referencing object.
#[must_use]
pub fn placeholder_for(
    reference: &BoundaryReference,
    referenced_by: impl Into<String>,
    fingerprint: [u8; 32],
) -> ImportedPlaceholder {
    ImportedPlaceholder {
        schema: reference.target.schema.clone(),
        name: reference.target.name.clone(),
        referenced_by: vec![referenced_by.into()],
        hop: reference.depth(),
        provenance: crate::dto::SourceProvenance {
            provider_id: None,
            qualified_name: reference.target.qualified_name(),
            fingerprint,
            source_line: None,
        },
    }
}

/// Convenience: the diagnostics a provider records when boundary decisions
/// dropped or downgraded references — one `boundary-omitted` entry per
/// omitted object, one `boundary-capped` per placeholder that an
/// expansion policy had to downgrade (by cap or hop limit).
#[must_use]
pub fn boundary_diagnostics(
    request: &ImportRequest,
    decisions: &[(usize, BoundaryReference, ReferenceDecision)],
) -> ImportDiagnostics {
    let expanding = matches!(
        request.boundary,
        BoundaryPolicy::IncludeOneHop | BoundaryPolicy::IncludeTransitive
    );
    let mut diagnostics = ImportDiagnostics::default();
    for (_, reference, decision) in decisions {
        match decision {
            ReferenceDecision::Omit => diagnostics.push(ImportDiagnostic::boundary_omitted(
                reference.target.qualified_name(),
            )),
            ReferenceDecision::Placeholder if expanding => diagnostics.push(
                ImportDiagnostic::boundary_capped(reference.target.qualified_name()),
            ),
            ReferenceDecision::Placeholder | ReferenceDecision::Expand => {}
        }
    }
    diagnostics.normalize();
    diagnostics
}
