//! Localized labels for the Convert and import tab's statuses and reasons.

use sqlly_lance::transfer::{
    ChunkedImportStatus, ConversionStatus, LossKind, MediaQuarantineReason, MediaScanStatus,
    MediaStorage, RecoveryAction, RunState,
};

use super::model::{IoValidation, WriteBlock};

fn text(key: &'static str) -> String {
    crate::localization::text(key)
}

pub(super) fn write_block_text(block: WriteBlock) -> String {
    match block {
        WriteBlock::ProfileReadOnly => text("lance.io.write_block_profile"),
        WriteBlock::RuntimeReadOnly => text("lance.io.write_block_runtime"),
        WriteBlock::Historical(version) => crate::localization::format(
            "lance.io.write_block_historical",
            &[("version", &version.to_string())],
        ),
    }
}

pub(super) fn validation_text(validation: &IoValidation) -> String {
    match validation {
        IoValidation::SourceRequired => text("lance.io.validation_source_required"),
        IoValidation::TargetRequired => text("lance.io.validation_target_required"),
        IoValidation::FolderRequired => text("lance.io.validation_folder_required"),
        IoValidation::TableRequired => text("lance.io.validation_table_required"),
        IoValidation::TableInvalid => text("lance.io.validation_table_invalid"),
        IoValidation::LanceToLance => text("lance.io.validation_lance_to_lance"),
        IoValidation::StorageChoiceRequired => text("lance.io.validation_storage_required"),
        IoValidation::ScanRequired => text("lance.io.validation_scan_required"),
        IoValidation::ManifestEmpty => text("lance.io.validation_manifest_empty"),
        IoValidation::Write(block) => write_block_text(*block),
    }
}

pub(super) fn conversion_status_text(status: ConversionStatus) -> String {
    text(match status {
        ConversionStatus::Validated => "lance.io.conversion_validated",
        ConversionStatus::ValidationFailed => "lance.io.conversion_validation_failed",
        ConversionStatus::RowLimitReached => "lance.io.conversion_row_limit",
        ConversionStatus::ByteLimitReached => "lance.io.conversion_byte_limit",
        ConversionStatus::Cancelled => "lance.io.conversion_cancelled",
    })
}

pub(super) fn loss_kind_text(kind: LossKind) -> String {
    text(match kind {
        LossKind::ColumnMissing => "lance.io.loss_column_missing",
        LossKind::TypeChanged => "lance.io.loss_type_changed",
        LossKind::NestedFieldChanged => "lance.io.loss_nested_changed",
        LossKind::NullabilityChanged => "lance.io.loss_nullability_changed",
        LossKind::FieldMetadataChanged => "lance.io.loss_field_metadata_changed",
        LossKind::SchemaMetadataChanged => "lance.io.loss_schema_metadata_changed",
    })
}

pub(super) fn scan_status_text(status: MediaScanStatus) -> String {
    text(match status {
        MediaScanStatus::Completed => "lance.io.scan_completed",
        MediaScanStatus::FileLimitReached => "lance.io.scan_file_limit",
        MediaScanStatus::Cancelled => "lance.io.scan_cancelled",
    })
}

pub(super) fn quarantine_reason_text(reason: MediaQuarantineReason) -> String {
    text(match reason {
        MediaQuarantineReason::SymlinkNotFollowed => "lance.io.quarantine_symlink",
        MediaQuarantineReason::OutsideRoot => "lance.io.quarantine_outside_root",
        MediaQuarantineReason::SpecialFile => "lance.io.quarantine_special_file",
        MediaQuarantineReason::DepthLimit => "lance.io.quarantine_depth_limit",
        MediaQuarantineReason::NonUtf8Path => "lance.io.quarantine_non_utf8",
        MediaQuarantineReason::Unreadable => "lance.io.quarantine_unreadable",
        MediaQuarantineReason::TooLarge => "lance.io.quarantine_too_large",
        MediaQuarantineReason::UnrecognizedType => "lance.io.quarantine_unrecognized",
        MediaQuarantineReason::CorruptImage => "lance.io.quarantine_corrupt_image",
    })
}

pub(super) fn storage_text(storage: MediaStorage) -> String {
    text(match storage {
        MediaStorage::EmbeddedBytes => "lance.io.storage_embedded",
        MediaStorage::UriReference => "lance.io.storage_uri",
    })
}

pub(super) fn chunked_status_text(status: ChunkedImportStatus) -> String {
    text(match status {
        ChunkedImportStatus::Published => "lance.io.chunked_published",
        ChunkedImportStatus::Cancelled => "lance.io.chunked_cancelled",
        ChunkedImportStatus::Interrupted => "lance.io.chunked_interrupted",
        ChunkedImportStatus::Rejected => "lance.io.chunked_rejected",
        ChunkedImportStatus::Aborted => "lance.io.chunked_aborted",
        ChunkedImportStatus::RowLimitReached => "lance.io.chunked_row_limit",
    })
}

pub(super) fn run_state_text(state: Option<RunState>) -> String {
    text(match state {
        Some(RunState::InProgress) => "lance.io.run_in_progress",
        Some(RunState::Failed) => "lance.io.run_failed",
        Some(RunState::Completed) => "lance.io.run_completed",
        None => "lance.io.run_unreadable",
    })
}

pub(super) fn recovery_action_text(action: RecoveryAction) -> String {
    text(match action {
        RecoveryAction::Resume => "lance.io.resume_button",
        RecoveryAction::Publish => "lance.io.publish_button",
        RecoveryAction::Discard => "lance.io.discard_button",
    })
}
