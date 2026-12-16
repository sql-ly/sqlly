//! Localized text for the references section.

use sqlly_lance::history::LineageStep;

use super::super::management_model::PreviewGate;
use super::refs_model::{RefKind, RefsGate, RefsNotice};
use super::text::time_preview_gate_text;

pub(super) fn refs_gate_text(gate: &RefsGate) -> String {
    match gate {
        RefsGate::Permission(PreviewGate::ProfileReadOnly) => {
            crate::localization::text("lance.time_machine.refs.gate_profile_read_only")
        }
        RefsGate::Permission(PreviewGate::RuntimeReadOnly) => {
            crate::localization::text("lance.time_machine.refs.gate_runtime_read_only")
        }
        RefsGate::Permission(PreviewGate::HistoricalCheckout(version)) => {
            crate::localization::format(
                "lance.time_machine.refs.gate_historical_checkout",
                &[("version", &version.to_string())],
            )
        }
        RefsGate::Permission(gate) => time_preview_gate_text(*gate),
        RefsGate::RefsNotLoaded => {
            crate::localization::text("lance.time_machine.refs.gate_not_loaded")
        }
        RefsGate::NameRequired => {
            crate::localization::text("lance.time_machine.refs.gate_name_required")
        }
        RefsGate::NameInvalid => {
            crate::localization::text("lance.time_machine.refs.gate_name_invalid")
        }
        RefsGate::MainBranchReserved => {
            crate::localization::text("lance.time_machine.refs.gate_main_reserved")
        }
        RefsGate::NameTaken(RefKind::Tag) => {
            crate::localization::text("lance.time_machine.refs.gate_tag_taken")
        }
        RefsGate::NameTaken(RefKind::Branch) => {
            crate::localization::text("lance.time_machine.refs.gate_branch_taken")
        }
        RefsGate::VersionRequired => {
            crate::localization::text("lance.time_machine.refs.gate_version_required")
        }
        RefsGate::UnknownRef(RefKind::Tag) => {
            crate::localization::text("lance.time_machine.refs.gate_unknown_tag")
        }
        RefsGate::UnknownRef(RefKind::Branch) => {
            crate::localization::text("lance.time_machine.refs.gate_unknown_branch")
        }
        RefsGate::ConfirmationMismatch => {
            crate::localization::text("lance.time_machine.refs.gate_confirmation_mismatch")
        }
        RefsGate::DeleteNotRequested => {
            crate::localization::text("lance.time_machine.refs.gate_delete_not_requested")
        }
        RefsGate::CopyDestinationRelative => {
            crate::localization::text("lance.time_machine.refs.gate_copy_destination")
        }
    }
}

pub(super) fn refs_notice_text(notice: &RefsNotice) -> String {
    match notice {
        RefsNotice::TagCreated { name, version } => crate::localization::format(
            "lance.time_machine.refs.tag_created",
            &[("name", name.clone()), ("version", version.to_string())],
        ),
        RefsNotice::TagDeleted(name) => crate::localization::format(
            "lance.time_machine.refs.tag_deleted",
            &[("name", name.as_str())],
        ),
        RefsNotice::BranchCreated { name, version } => crate::localization::format(
            "lance.time_machine.refs.branch_created",
            &[("name", name.clone()), ("version", version.to_string())],
        ),
        RefsNotice::BranchDeleted(name) => crate::localization::format(
            "lance.time_machine.refs.branch_deleted",
            &[("name", name.as_str())],
        ),
    }
}

/// `fix@4 ← main@3`: nearest parent first, as the engine records it.
pub(super) fn lineage_text(lineage: &[LineageStep]) -> String {
    let main = crate::localization::text("lance.time_machine.refs.main_branch");
    lineage
        .iter()
        .map(|step| {
            format!(
                "{}@{}",
                step.branch.as_deref().unwrap_or(main.as_str()),
                step.version
            )
        })
        .collect::<Vec<_>>()
        .join(" ← ")
}
