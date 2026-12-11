//! The one table of which explorer actions apply to which object kinds, and
//! which of them can act on a multi-selection. The right-click menu over a
//! multi-selection and the selection banner's buttons both read it, so the
//! two can never offer different things.
//!
//! The rule: one selected object offers every action its kind supports; two
//! or more offer only actions that have a real bulk implementation *and*
//! support every selected kind (a table + a view get the intersection).
//! Single-only actions (rename, designers, properties, …) are declared here
//! with `multi: false` so the matrix is complete, but the per-kind single
//! menus in `menus.rs` stay the source of the single-object menu itself.

use super::BulkObjectKind;
use super::model::NodeKind;

/// Every explorer object action the multi-selection matrix knows about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectActionId {
    SelectTop,
    ScriptCreate,
    ScriptDrop,
    ExportData,
    Maintenance,
    CopyNames,
    CopyQualifiedNames,
    HideSchemas,
    // Single-object only: no bulk form exists.
    ScriptAlter,
    Rename,
    EditDefinition,
    EditStructure,
    DesignQuery,
    ViewData,
    RunRoutine,
    Properties,
}

/// One action's declaration.
pub struct ObjectActionSpec {
    pub id: ObjectActionId,
    /// Kinds the action applies to.
    pub kinds: &'static [BulkObjectKind],
    /// Whether a bulk implementation exists (acts on every selected object).
    pub multi: bool,
    /// Changes or removes objects: needs a connection whose safety settings
    /// allow mutations.
    pub mutates: bool,
    /// Banner / bulk-menu label (bulk actions only).
    pub label_key: &'static str,
}

use BulkObjectKind as K;
const OBJECTS: &[BulkObjectKind] = &[K::Table, K::View, K::Procedure, K::Function];
const ALL: &[BulkObjectKind] = &[K::Table, K::View, K::Procedure, K::Function, K::Schema];
const RELATIONS: &[BulkObjectKind] = &[K::Table, K::View];
const ROUTINES: &[BulkObjectKind] = &[K::Procedure, K::Function];
const DEFINED: &[BulkObjectKind] = &[K::View, K::Procedure, K::Function];

const fn spec(
    id: ObjectActionId,
    kinds: &'static [BulkObjectKind],
    multi: bool,
    mutates: bool,
    label_key: &'static str,
) -> ObjectActionSpec {
    ObjectActionSpec {
        id,
        kinds,
        multi,
        mutates,
        label_key,
    }
}

/// The matrix, in menu/banner display order.
pub const OBJECT_ACTIONS: &[ObjectActionSpec] = {
    use ObjectActionId as A;
    &[
        spec(
            A::SelectTop,
            RELATIONS,
            true,
            false,
            "explorer.schema_render.bulk_select_top",
        ),
        spec(
            A::ScriptCreate,
            OBJECTS,
            true,
            false,
            "explorer.schema_render.bulk_script_create",
        ),
        spec(
            A::ScriptDrop,
            OBJECTS,
            true,
            true,
            "explorer.schema_render.bulk_script_drop",
        ),
        spec(
            A::ExportData,
            &[K::Table],
            true,
            false,
            "explorer.schema_render.bulk_export_data",
        ),
        spec(
            A::Maintenance,
            &[K::Table],
            true,
            false,
            "explorer.schema_render.bulk_maintenance",
        ),
        spec(
            A::CopyNames,
            ALL,
            true,
            false,
            "explorer.schema_render.bulk_copy_names",
        ),
        spec(
            A::CopyQualifiedNames,
            ALL,
            true,
            false,
            "explorer.schema_render.bulk_copy_qualified_names",
        ),
        spec(
            A::HideSchemas,
            &[K::Schema],
            true,
            false,
            "explorer.schema_render.bulk_hide_schemas",
        ),
        spec(A::ScriptAlter, OBJECTS, false, false, ""),
        spec(A::Rename, OBJECTS, false, true, ""),
        spec(A::EditDefinition, DEFINED, false, false, ""),
        spec(A::EditStructure, &[K::Table], false, false, ""),
        spec(A::DesignQuery, RELATIONS, false, false, ""),
        spec(A::ViewData, RELATIONS, false, false, ""),
        spec(A::RunRoutine, ROUTINES, false, false, ""),
        spec(A::Properties, ALL, false, false, ""),
    ]
};

/// Whether `spec` applies to a selection of `kinds` (one entry per selected
/// object). Empty selections get nothing.
pub fn applies(spec: &ObjectActionSpec, kinds: &[BulkObjectKind]) -> bool {
    if kinds.is_empty() || (kinds.len() > 1 && !spec.multi) {
        return false;
    }
    kinds.iter().all(|k| spec.kinds.contains(k))
}

/// Every action valid for the selection, in display order.
pub fn actions_for(kinds: &[BulkObjectKind]) -> Vec<&'static ObjectActionSpec> {
    OBJECT_ACTIONS
        .iter()
        .filter(|s| applies(s, kinds))
        .collect()
}

/// The bulk-capable subset — what the banner and the multi-selection menu
/// offer (they only have bulk handlers, even when one object is selected).
pub fn bulk_actions_for(kinds: &[BulkObjectKind]) -> Vec<&'static ObjectActionSpec> {
    actions_for(kinds).into_iter().filter(|s| s.multi).collect()
}

/// The multi-selection kind of a tree node, or `None` when the node cannot
/// join a multi-selection.
pub fn selectable_kind(kind: &NodeKind) -> Option<BulkObjectKind> {
    match kind {
        NodeKind::Table { .. } => Some(K::Table),
        NodeKind::View { .. } => Some(K::View),
        NodeKind::Procedure { .. } => Some(K::Procedure),
        NodeKind::Function { .. } => Some(K::Function),
        NodeKind::SchemaFolder { .. } => Some(K::Schema),
        _ => None,
    }
}

pub fn is_multi_selectable(kind: &NodeKind) -> bool {
    selectable_kind(kind).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ObjectActionId as A;

    fn ids(kinds: &[BulkObjectKind]) -> Vec<ObjectActionId> {
        actions_for(kinds).iter().map(|s| s.id).collect()
    }

    #[test]
    fn single_table_offers_bulk_and_single_only_actions() {
        let got = ids(&[K::Table]);
        for id in [
            A::SelectTop,
            A::ScriptCreate,
            A::ScriptDrop,
            A::ExportData,
            A::Maintenance,
            A::Rename,
            A::EditStructure,
            A::Properties,
        ] {
            assert!(got.contains(&id), "{id:?} missing from {got:?}");
        }
        assert!(!got.contains(&A::HideSchemas));
        assert!(!got.contains(&A::RunRoutine));
    }

    #[test]
    fn many_tables_drop_single_only_actions() {
        assert_eq!(
            ids(&[K::Table, K::Table, K::Table]),
            vec![
                A::SelectTop,
                A::ScriptCreate,
                A::ScriptDrop,
                A::ExportData,
                A::Maintenance,
                A::CopyNames,
                A::CopyQualifiedNames,
            ]
        );
    }

    #[test]
    fn table_plus_view_gets_the_intersection() {
        assert_eq!(
            ids(&[K::Table, K::View]),
            vec![
                A::SelectTop,
                A::ScriptCreate,
                A::ScriptDrop,
                A::CopyNames,
                A::CopyQualifiedNames,
            ]
        );
    }

    #[test]
    fn routines_script_but_never_select() {
        let got = ids(&[K::Procedure, K::Function]);
        assert_eq!(
            got,
            vec![
                A::ScriptCreate,
                A::ScriptDrop,
                A::CopyNames,
                A::CopyQualifiedNames
            ]
        );
    }

    #[test]
    fn schemas_hide_and_copy_and_mixing_with_objects_leaves_copy_only() {
        assert_eq!(
            ids(&[K::Schema, K::Schema]),
            vec![A::CopyNames, A::CopyQualifiedNames, A::HideSchemas]
        );
        assert_eq!(
            ids(&[K::Schema, K::Table]),
            vec![A::CopyNames, A::CopyQualifiedNames]
        );
    }

    #[test]
    fn bulk_subset_for_one_object_excludes_single_only() {
        let got: Vec<_> = bulk_actions_for(&[K::View]).iter().map(|s| s.id).collect();
        assert_eq!(
            got,
            vec![
                A::SelectTop,
                A::ScriptCreate,
                A::ScriptDrop,
                A::CopyNames,
                A::CopyQualifiedNames
            ]
        );
        assert!(actions_for(&[]).is_empty());
        assert!(
            OBJECT_ACTIONS
                .iter()
                .filter(|s| s.multi)
                .all(|s| !s.label_key.is_empty())
        );
    }
}
