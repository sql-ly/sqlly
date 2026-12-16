//! Pure state for label correction in the review queue and for the reusable
//! filter export: the multi-item selection, why writing is blocked, the
//! correction request handed to the update preview, the old → new rows shown
//! before any write, and the exported predicate. Nothing here touches GPUI.

use serde::{Deserialize, Serialize};
use sqlly_services::media_lab::{
    IdLiteralKind, LabelChange, LabelCorrectionRequest, MAX_LABEL_CORRECTION_IDS, MediaItemSummary,
    id_in_predicate, quote_lance_identifier, quote_lance_string, unique_ids,
};

use super::media_explorer_model::{GalleryFilter, MediaForm, NULL_LABEL, ReviewFilterKind};
use crate::lance::lab_backend::LabSchema;
use crate::lance::management_model::{PreviewGate, ReviewGuard};

pub const REUSABLE_FILTER_SCHEMA_VERSION: u32 = 1;
pub const REUSABLE_FILTER_KIND: &str = "sqlly.lance.media_filter";

/// The items picked for a label correction, unique and in pick order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LabelSelection {
    ids: Vec<String>,
}

impl LabelSelection {
    pub fn ids(&self) -> &[String] {
        &self.ids
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.iter().any(|selected| selected == id)
    }

    /// Adds ids not already selected; returns how many were new.
    pub fn add<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) -> usize {
        let mut added = 0;
        for id in ids {
            if !self.contains(id) {
                self.ids.push(id.to_owned());
                added += 1;
            }
        }
        added
    }

    pub fn clear(&mut self) {
        self.ids.clear();
    }

    /// Drops ids the freshly loaded gallery no longer contains.
    pub fn retain_known(&mut self, items: &[MediaItemSummary]) {
        self.ids
            .retain(|id| items.iter().any(|item| &item.id == id));
    }
}

/// Why the panel cannot write labels right now. Cloud profiles never write;
/// the rest is the shared [`PreviewGate`] of the management panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelWriteBlock {
    CloudReadOnly,
    Gate(PreviewGate),
}

impl LabelWriteBlock {
    /// `true` when the block is the profile or view, not the panel's own
    /// "enable writes" switch.
    pub fn is_context(self) -> bool {
        !matches!(self, Self::Gate(PreviewGate::PanelWriteLocked))
    }
}

pub fn write_block(cloud: bool, guard: &ReviewGuard) -> Option<LabelWriteBlock> {
    if cloud {
        return Some(LabelWriteBlock::CloudReadOnly);
    }
    guard.preview_gate().err().map(LabelWriteBlock::Gate)
}

/// A correction that cannot be previewed yet, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorrectionIssue {
    Blocked(LabelWriteBlock),
    GalleryRequired,
    NoSelection,
    TooManySelected,
    IdColumnRequired,
    LabelColumnRequired,
    LabelRequired,
    InvalidIds(String),
}

/// Columns a label can be written to: text columns other than the id and the
/// media source.
pub fn writable_label_columns(schema: &LabSchema, form: &MediaForm) -> Vec<String> {
    schema
        .text_columns
        .iter()
        .filter(|column| Some(column.as_str()) != form.id_column.as_deref())
        .filter(|column| Some(column.as_str()) != form.source_column.as_deref())
        .cloned()
        .collect()
}

pub fn id_kind(schema: &LabSchema, id_column: &str) -> IdLiteralKind {
    if schema.text_columns.iter().any(|column| column == id_column) {
        IdLiteralKind::Text
    } else {
        IdLiteralKind::Integer
    }
}

/// The request the update preview runs, after every local check passed.
pub fn correction_request(
    table: &str,
    schema: &LabSchema,
    form: &MediaForm,
    label_column: Option<&str>,
    new_label: &str,
    selection: &LabelSelection,
) -> Result<LabelCorrectionRequest, CorrectionIssue> {
    if selection.is_empty() {
        return Err(CorrectionIssue::NoSelection);
    }
    if selection.len() > MAX_LABEL_CORRECTION_IDS {
        return Err(CorrectionIssue::TooManySelected);
    }
    let id_column = form
        .id_column
        .clone()
        .ok_or(CorrectionIssue::IdColumnRequired)?;
    let label_column = label_column
        .filter(|column| {
            writable_label_columns(schema, form)
                .iter()
                .any(|c| c == column)
        })
        .ok_or(CorrectionIssue::LabelColumnRequired)?;
    if new_label.trim().is_empty() {
        return Err(CorrectionIssue::LabelRequired);
    }
    let kind = id_kind(schema, &id_column);
    id_in_predicate(&id_column, kind, selection.ids())
        .map_err(|error| CorrectionIssue::InvalidIds(error.to_string()))?;
    Ok(LabelCorrectionRequest {
        table: table.to_owned(),
        id_column,
        id_kind: kind,
        label_column: label_column.to_owned(),
        new_label: new_label.to_owned(),
        ids: selection.ids().to_vec(),
    })
}

/// One selected record in the before/after review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelPreviewRow {
    pub id: String,
    pub before: String,
    pub after: String,
    pub outcome: PreviewOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewOutcome {
    Changes,
    AlreadySet,
    /// The preview sample did not include this record (sample limit).
    NotSampled,
}

impl PreviewOutcome {
    pub fn key(self) -> &'static str {
        match self {
            Self::Changes => "lance.media.labels.outcome_changes",
            Self::AlreadySet => "lance.media.labels.outcome_already_set",
            Self::NotSampled => "lance.media.labels.outcome_not_sampled",
        }
    }
}

fn label_text(value: Option<&String>) -> String {
    value.cloned().unwrap_or_else(|| NULL_LABEL.to_owned())
}

/// The selected records in selection order with their previewed old and new
/// labels.
pub fn preview_rows(selected: &[String], changes: &[LabelChange]) -> Vec<LabelPreviewRow> {
    unique_ids(selected)
        .into_iter()
        .map(|id| match changes.iter().find(|change| change.id == id) {
            Some(change) => LabelPreviewRow {
                before: label_text(change.before.as_ref()),
                after: label_text(change.after.as_ref()),
                outcome: if change.changes() {
                    PreviewOutcome::Changes
                } else {
                    PreviewOutcome::AlreadySet
                },
                id,
            },
            None => LabelPreviewRow {
                id,
                before: String::new(),
                after: String::new(),
                outcome: PreviewOutcome::NotSampled,
            },
        })
        .collect()
}

/// How the exported WHERE clause was derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredicateKind {
    /// A label filter, valid across the whole table.
    LabelValue,
    /// Review filters are computed in the panel (duplicates, mismatches,
    /// unreadable media), so they export as the ids they matched on the
    /// loaded page.
    MatchedIds,
    /// Nothing matched on the loaded page.
    Empty,
}

/// The reusable filter: a WHERE clause plus enough context to replay it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReusableFilter {
    pub kind: String,
    pub schema_version: u32,
    pub table: String,
    /// The dataset version the gallery was read at.
    pub version: u64,
    pub id_column: String,
    pub label_column: Option<String>,
    pub filter: ReviewFilterKind,
    pub label: Option<String>,
    pub predicate_kind: PredicateKind,
    pub where_sql: String,
    pub matched_ids: Vec<String>,
    pub selected_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterExportIssue {
    GalleryRequired,
    IdColumnRequired,
    InvalidIds(String),
}

fn filter_kind(filter: &GalleryFilter) -> (ReviewFilterKind, Option<String>) {
    match filter {
        GalleryFilter::All => (ReviewFilterKind::All, None),
        GalleryFilter::NeedsReview => (ReviewFilterKind::NeedsReview, None),
        GalleryFilter::LabelMismatch => (ReviewFilterKind::LabelMismatch, None),
        GalleryFilter::Duplicates => (ReviewFilterKind::Duplicates, None),
        GalleryFilter::BlockedOrCorrupt => (ReviewFilterKind::BlockedOrCorrupt, None),
        GalleryFilter::Label(label) => (ReviewFilterKind::Label, Some(label.clone())),
    }
}

/// Builds the reusable filter for the current gallery filter. A label filter
/// becomes a label predicate; every other filter becomes an id list of the
/// items it matched, because those filters are computed, not stored.
pub fn reusable_filter(
    table: &str,
    version: u64,
    schema: &LabSchema,
    form: &MediaForm,
    filter: &GalleryFilter,
    matched_ids: &[String],
    selected_ids: &[String],
) -> Result<ReusableFilter, FilterExportIssue> {
    let id_column = form
        .id_column
        .clone()
        .ok_or(FilterExportIssue::IdColumnRequired)?;
    let (kind, label) = filter_kind(filter);
    let label_predicate = match (filter, form.label_column.as_deref()) {
        (GalleryFilter::Label(label), Some(column)) => Some(if label == NULL_LABEL {
            format!("{} IS NULL", quote_lance_identifier(column))
        } else {
            format!(
                "{} = {}",
                quote_lance_identifier(column),
                quote_lance_string(label)
            )
        }),
        _ => None,
    };
    let matched_ids = unique_ids(matched_ids);
    let (predicate_kind, where_sql) = match label_predicate {
        Some(predicate) => (PredicateKind::LabelValue, predicate),
        None if matched_ids.is_empty() => (PredicateKind::Empty, "FALSE".to_owned()),
        None => (
            PredicateKind::MatchedIds,
            id_in_predicate(&id_column, id_kind(schema, &id_column), &matched_ids)
                .map_err(|error| FilterExportIssue::InvalidIds(error.to_string()))?,
        ),
    };
    Ok(ReusableFilter {
        kind: REUSABLE_FILTER_KIND.to_owned(),
        schema_version: REUSABLE_FILTER_SCHEMA_VERSION,
        table: table.to_owned(),
        version,
        id_column,
        label_column: form.label_column.clone(),
        filter: kind,
        label,
        predicate_kind,
        where_sql,
        matched_ids,
        selected_ids: unique_ids(selected_ids),
    })
}

impl ReusableFilter {
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use sqlly_services::media_lab::MediaItemStatus;

    use super::*;
    use crate::lance::management_model::WritePermission;

    fn schema() -> LabSchema {
        LabSchema {
            resolved_version: 4,
            columns: Vec::new(),
            vector_columns: Vec::new(),
            id_columns: vec!["item_id".into(), "rank".into(), "label".into()],
            text_columns: vec!["item_id".into(), "rel_path".into(), "label".into()],
            binary_columns: Vec::new(),
            scalar_columns: vec!["item_id".into(), "rank".into(), "label".into()],
        }
    }

    fn form() -> MediaForm {
        MediaForm {
            id_column: Some("item_id".into()),
            source_column: Some("rel_path".into()),
            label_column: Some("label".into()),
            ..MediaForm::default()
        }
    }

    fn item(id: &str) -> MediaItemSummary {
        MediaItemSummary {
            id: id.into(),
            source_reference: None,
            status: MediaItemStatus::Valid,
            descriptor: None,
            sha256: None,
            label: None,
            expected_label: None,
            label_mismatch: false,
            vector: None,
            preview_bytes: None,
        }
    }

    fn guard(permission: WritePermission, unlocked: bool) -> ReviewGuard {
        let mut guard = ReviewGuard::new(permission);
        guard.set_panel_write_enabled(unlocked);
        guard
    }

    const WRITABLE: WritePermission = WritePermission {
        profile_write_opt_in: true,
        runtime_read_only: false,
        historical_checkout: None,
    };

    #[test]
    fn selection_is_unique_ordered_and_pruned() {
        let mut selection = LabelSelection::default();
        assert_eq!(selection.add(["m3", "m1", "m3"]), 2);
        assert_eq!(selection.add(["m1", "m2"]), 1);
        assert_eq!(selection.ids(), ["m3", "m1", "m2"]);
        selection.retain_known(&[item("m2"), item("m9")]);
        assert_eq!(selection.ids(), ["m2"]);
        assert_eq!(selection.len(), 1);
        selection.clear();
        assert!(selection.is_empty());
    }

    #[test]
    fn writes_are_blocked_for_cloud_read_only_and_historical_views() {
        assert_eq!(
            write_block(true, &guard(WRITABLE, true)),
            Some(LabelWriteBlock::CloudReadOnly)
        );
        let read_only = WritePermission {
            profile_write_opt_in: false,
            ..WRITABLE
        };
        assert_eq!(
            write_block(false, &guard(read_only, true)),
            Some(LabelWriteBlock::Gate(PreviewGate::ProfileReadOnly))
        );
        let runtime = WritePermission {
            runtime_read_only: true,
            ..WRITABLE
        };
        assert_eq!(
            write_block(false, &guard(runtime, true)),
            Some(LabelWriteBlock::Gate(PreviewGate::RuntimeReadOnly))
        );
        let historical = WritePermission {
            historical_checkout: Some(3),
            ..WRITABLE
        };
        let blocked = write_block(false, &guard(historical, true)).unwrap();
        assert_eq!(
            blocked,
            LabelWriteBlock::Gate(PreviewGate::HistoricalCheckout(3))
        );
        assert!(blocked.is_context());
        let locked = write_block(false, &guard(WRITABLE, false)).unwrap();
        assert_eq!(locked, LabelWriteBlock::Gate(PreviewGate::PanelWriteLocked));
        assert!(!locked.is_context());
        assert_eq!(write_block(false, &guard(WRITABLE, true)), None);
    }

    #[test]
    fn correction_request_checks_every_input() {
        let schema = schema();
        let form = form();
        let mut selection = LabelSelection::default();
        let request = |selection: &LabelSelection, column: Option<&str>, label: &str| {
            correction_request("media", &schema, &form, column, label, selection)
        };
        assert_eq!(
            request(&selection, Some("label"), "boot"),
            Err(CorrectionIssue::NoSelection)
        );
        selection.add(["o'brien", "m2"]);
        assert_eq!(
            request(&selection, None, "boot"),
            Err(CorrectionIssue::LabelColumnRequired)
        );
        // Only text columns other than the id and source accept a label.
        for column in ["item_id", "rel_path", "rank"] {
            assert_eq!(
                request(&selection, Some(column), "boot"),
                Err(CorrectionIssue::LabelColumnRequired)
            );
        }
        assert_eq!(
            request(&selection, Some("label"), "  "),
            Err(CorrectionIssue::LabelRequired)
        );
        let ok = request(&selection, Some("label"), "boot").unwrap();
        assert_eq!(ok.id_kind, IdLiteralKind::Text);
        assert_eq!(ok.ids, vec!["o'brien".to_owned(), "m2".to_owned()]);

        let numeric = MediaForm {
            id_column: Some("rank".into()),
            ..form.clone()
        };
        let issue = correction_request("media", &schema, &numeric, Some("label"), "x", &selection)
            .unwrap_err();
        assert!(matches!(issue, CorrectionIssue::InvalidIds(_)));
        let no_id = MediaForm {
            id_column: None,
            ..form.clone()
        };
        assert_eq!(
            correction_request("media", &schema, &no_id, Some("label"), "x", &selection),
            Err(CorrectionIssue::IdColumnRequired)
        );
        let mut many = LabelSelection::default();
        let ids: Vec<String> = (0..=MAX_LABEL_CORRECTION_IDS)
            .map(|i| i.to_string())
            .collect();
        many.add(ids.iter().map(String::as_str));
        assert_eq!(
            request(&many, Some("label"), "x"),
            Err(CorrectionIssue::TooManySelected)
        );
    }

    #[test]
    fn preview_rows_follow_the_selection_and_name_each_outcome() {
        let changes = vec![
            LabelChange {
                id: "m2".into(),
                before: Some("bag".into()),
                after: Some("boot".into()),
            },
            LabelChange {
                id: "m1".into(),
                before: Some("boot".into()),
                after: Some("boot".into()),
            },
            LabelChange {
                id: "m4".into(),
                before: None,
                after: Some("boot".into()),
            },
        ];
        let selected = ["m1", "m2", "m4", "m9"].map(str::to_owned);
        let rows = preview_rows(&selected, &changes);
        assert_eq!(
            rows.iter().map(|row| row.outcome).collect::<Vec<_>>(),
            vec![
                PreviewOutcome::AlreadySet,
                PreviewOutcome::Changes,
                PreviewOutcome::Changes,
                PreviewOutcome::NotSampled,
            ]
        );
        assert_eq!(rows[1].before, "bag");
        assert_eq!(rows[1].after, "boot");
        assert_eq!(rows[2].before, NULL_LABEL);
        assert!(rows[3].before.is_empty());
    }

    #[test]
    fn label_filters_export_as_a_label_predicate() {
        let exported = reusable_filter(
            "media",
            7,
            &schema(),
            &form(),
            &GalleryFilter::Label("kid's shoe".into()),
            &["m1".into()],
            &["m1".into(), "m1".into()],
        )
        .unwrap();
        assert_eq!(exported.predicate_kind, PredicateKind::LabelValue);
        assert_eq!(exported.where_sql, "`label` = 'kid''s shoe'");
        assert_eq!(exported.selected_ids, vec!["m1".to_owned()]);
        let json: serde_json::Value = serde_json::from_str(&exported.to_json()).unwrap();
        assert_eq!(json["kind"], REUSABLE_FILTER_KIND);
        assert_eq!(json["table"], "media");
        assert_eq!(json["version"], 7);
        assert_eq!(json["filter"], "label");
        assert_eq!(json["label"], "kid's shoe");
        assert_eq!(json["where_sql"], "`label` = 'kid''s shoe'");
        assert_eq!(json["selected_ids"], serde_json::json!(["m1"]));

        let null = reusable_filter(
            "media",
            7,
            &schema(),
            &form(),
            &GalleryFilter::Label(NULL_LABEL.into()),
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(null.where_sql, "`label` IS NULL");
    }

    #[test]
    fn computed_filters_export_their_matched_ids() {
        let exported = reusable_filter(
            "media",
            7,
            &schema(),
            &form(),
            &GalleryFilter::Duplicates,
            &["m1".into(), "o'brien".into(), "m1".into()],
            &[],
        )
        .unwrap();
        assert_eq!(exported.predicate_kind, PredicateKind::MatchedIds);
        assert_eq!(exported.where_sql, "`item_id` IN ('m1', 'o''brien')");
        assert_eq!(exported.matched_ids.len(), 2);
        let parsed: ReusableFilter = serde_json::from_str(&exported.to_json()).unwrap();
        assert_eq!(parsed, exported);

        let empty = reusable_filter(
            "media",
            7,
            &schema(),
            &form(),
            &GalleryFilter::NeedsReview,
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(empty.predicate_kind, PredicateKind::Empty);
        assert_eq!(empty.where_sql, "FALSE");
        let no_id = MediaForm {
            id_column: None,
            ..form()
        };
        assert_eq!(
            reusable_filter("media", 7, &schema(), &no_id, &GalleryFilter::All, &[], &[]),
            Err(FilterExportIssue::IdColumnRequired)
        );
    }

    #[test]
    fn a_full_selection_builds_a_preview_the_mutation_engine_accepts() {
        let mut selection = LabelSelection::default();
        let ids: Vec<String> = (0..MAX_LABEL_CORRECTION_IDS)
            .map(|i| format!("m{i}"))
            .collect();
        selection.add(ids.iter().map(String::as_str));
        let request = correction_request(
            "media",
            &schema(),
            &form(),
            Some("label"),
            "boot",
            &selection,
        )
        .unwrap();
        assert_eq!(request.ids.len(), MAX_LABEL_CORRECTION_IDS);
        sqlly_services::media_lab::label_update_intent(&request).unwrap();
        let options = crate::lance::management_backend::mutation_preview_options(
            super::super::corrections::LABEL_SAMPLE_LIMIT,
        );
        options.validate().unwrap();
    }
}
