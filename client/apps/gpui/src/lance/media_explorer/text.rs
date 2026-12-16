//! Localized labels and status colors for media items and errors.

use super::*;

pub(super) fn option_label(label: &str) -> String {
    if label == NULL_LABEL {
        text("lance.media.unlabeled")
    } else {
        label.to_owned()
    }
}

/// Resolves the card's effective status in the active UI language, folding any
/// deferred thumbnail decode failure into an unreadable-image status at render
/// time.
pub(super) fn resolved_card_status(card: &GalleryCard) -> std::borrow::Cow<'_, MediaItemStatus> {
    if card.status == MediaItemStatus::Valid
        && let Some(reason) = &card.decode_error
    {
        let message = crate::localization::message(reason);
        std::borrow::Cow::Owned(undecodable_status(card.descriptor.as_ref(), &message))
    } else {
        std::borrow::Cow::Borrowed(&card.status)
    }
}

/// Text shown in place of a thumbnail. Every branch is a status, never a
/// silent blank.
pub(super) fn placeholder_key(card: &GalleryCard, decoded: bool) -> &'static str {
    let status = resolved_card_status(card);
    if av_unsupported(&status) {
        return "lance.media.preview_av_unsupported";
    }
    match &*status {
        MediaItemStatus::NullMedia => "lance.media.status_null_media",
        MediaItemStatus::BlockedRemoteUri { .. } => "lance.media.status_blocked_remote",
        MediaItemStatus::MissingApprovedRoot => "lance.media.status_missing_root",
        MediaItemStatus::FileNotFound { .. } => "lance.media.status_file_not_found",
        MediaItemStatus::CorruptOrUnsupported { .. } => "lance.media.status_corrupt",
        MediaItemStatus::Valid => {
            match card
                .descriptor
                .as_ref()
                .map(|descriptor| decodable(descriptor.kind))
            {
                Some(false) => "lance.media.preview_unsupported",
                _ if !card.has_preview => "lance.media.preview_too_large",
                _ if decoded => "lance.media.preview_evicted",
                _ => "lance.media.preview_decoding",
            }
        }
    }
}

pub(super) fn status_color(status: &MediaItemStatus) -> Hsla {
    match status {
        MediaItemStatus::Valid => Theme::success(),
        MediaItemStatus::NullMedia => Theme::text_dim(),
        MediaItemStatus::BlockedRemoteUri { .. }
        | MediaItemStatus::MissingApprovedRoot
        | MediaItemStatus::FileNotFound { .. } => Theme::warning(),
        MediaItemStatus::CorruptOrUnsupported { .. } => Theme::error(),
    }
}

pub(super) fn relation_color(relation: &SimilarityRelation) -> Hsla {
    match relation {
        SimilarityRelation::SelfItem => Theme::accent(),
        SimilarityRelation::ExactByteDuplicate => Theme::warning(),
        SimilarityRelation::NearDuplicateCandidate => Theme::warning(),
        SimilarityRelation::Neighbor => Theme::text(),
    }
}

pub(super) fn status_div(body: String, color: Hsla) -> AnyElement {
    div()
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(4.0)))
        .text_color(color)
        .child(body)
        .into_any_element()
}

pub(super) fn validation_text(error: MediaValidation) -> String {
    let key = match error {
        MediaValidation::IdColumnRequired => "lance.media.validation_id_column_required",
        MediaValidation::SourceColumnRequired => "lance.media.validation_source_column_required",
        MediaValidation::SameColumn => "lance.media.validation_same_column",
        MediaValidation::VectorColumnInvalid => "lance.media.validation_vector_column_invalid",
        MediaValidation::LabelColumnInvalid => "lance.media.validation_label_column_invalid",
        MediaValidation::ExpectedLabelColumnInvalid => {
            "lance.media.validation_expected_label_column_invalid"
        }
        MediaValidation::Limit => "lance.media.validation_limit",
        MediaValidation::Offset => "lance.media.validation_offset",
        MediaValidation::TopK => "lance.media.validation_top_k",
        MediaValidation::Threshold => "lance.media.validation_threshold",
        MediaValidation::ApprovedRootRequired => "lance.media.validation_approved_root_required",
        MediaValidation::ApprovedRootRelative => "lance.media.validation_approved_root_relative",
        MediaValidation::VectorRequiredForSimilarity => {
            "lance.media.validation_vector_required_for_similarity"
        }
    };
    text(key)
}

pub(super) fn filter_file_error_text(error: &FilterFileError) -> String {
    match error {
        FilterFileError::Read(error) => management_error_message(error),
        FilterFileError::Parse(error) => filter_error_text(error),
        FilterFileError::SchemaNotLoaded => text("lance.media.schema_not_loaded"),
        FilterFileError::ColumnsMissing => text("lance.media.filter_columns_missing"),
    }
}

pub(super) fn filter_error_text(error: &FilterError) -> String {
    match error {
        FilterError::InvalidJson(message) => {
            crate::localization::format("lance.media.filter_error_json", &[("message", message)])
        }
        FilterError::UnsupportedSchemaVersion(version) => {
            crate::localization::format("lance.media.filter_error_version", &[("version", version)])
        }
        FilterError::MissingLabel => text("lance.media.filter_error_missing_label"),
    }
}

pub(super) fn muted(body: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.82)))
        .text_color(Theme::text_dim())
        .child(body)
        .into_any_element()
}

pub(super) fn mib(bytes: usize) -> String {
    crate::localization::decimal(bytes as f64 / 1_048_576.0, 1)
}

/// "Unreadable image (truncated PNG)", or "Unreadable image" when the
/// decoder's reason names no format.
pub(super) fn unreadable_summary(unreadable: &UnreadableImage) -> String {
    match &unreadable.truncated_format {
        Some(format) => crate::localization::format(
            "lance.media.status_unreadable_truncated",
            &[("format", format)],
        ),
        None => text("lance.media.status_unreadable"),
    }
}

/// The Review queue's Detail cell in words, and the engine's own message
/// for the Original message column. Only an unreadable, blocked or missing
/// item has an engine message; its Detail is the same plain status the
/// gallery card shows, looked up from the item's `status` (the queue entry
/// carries only the engine's text). An exact duplicate names its twin
/// from `same_bytes` (the other ids in its group, original first) and
/// keeps the hash for the last column. Other reasons are plain data.
pub(super) fn review_detail(
    reason: &ReviewReason,
    status: Option<&MediaItemStatus>,
    same_bytes: &[String],
) -> (String, Option<String>) {
    if let ReviewReason::ExactByteDuplicate { sha256 } = reason
        && let Some((first, rest)) = same_bytes.split_first()
    {
        let words = if rest.is_empty() {
            crate::localization::format("lance.media.review_same_bytes_as", &[("id", first)])
        } else {
            crate::localization::format(
                "lance.media.review_same_bytes_as_more",
                &[
                    ("id", first),
                    ("count", &crate::localization::count(rest.len())),
                ],
            )
        };
        return (words, Some(sha256.clone()));
    }
    let ReviewReason::CorruptOrBlocked { detail } = reason else {
        return (review_reason_detail(reason), None);
    };
    let words = match status {
        Some(MediaItemStatus::BlockedRemoteUri { .. }) => text("lance.media.status_blocked_remote"),
        Some(MediaItemStatus::FileNotFound { .. }) => text("lance.media.status_file_not_found"),
        Some(MediaItemStatus::MissingApprovedRoot) => text("lance.media.status_missing_root"),
        Some(status) if unreadable_image(status).is_some() => {
            unreadable_summary(&unreadable_image(status).expect("checked"))
        }
        // Not in the loaded gallery (or a status the queue does not file
        // under this reason): read the engine's text as a decoder reason.
        _ => unreadable_summary(
            &unreadable_image(&MediaItemStatus::CorruptOrUnsupported {
                reason: detail.clone(),
            })
            .expect("a corrupt status always has a summary"),
        ),
    };
    (words, Some(detail.clone()))
}

/// Plain data behind a review reason: ids, hashes and distances only, so
/// the text needs no translation.
pub(super) fn review_reason_detail(reason: &ReviewReason) -> String {
    match reason {
        ReviewReason::ExactByteDuplicate { sha256 } => sha256.clone(),
        ReviewReason::NearDuplicateCandidate {
            anchor_id,
            distance_milli,
        } => format!(
            "{anchor_id} ({})",
            crate::lance::view_support::grid_distance((*distance_milli as f64) / 1_000.0)
        ),
        ReviewReason::LabelMismatch { stored, expected } => {
            format!("{stored} -> {expected}")
        }
        ReviewReason::CorruptOrBlocked { detail } => detail.clone(),
    }
}
