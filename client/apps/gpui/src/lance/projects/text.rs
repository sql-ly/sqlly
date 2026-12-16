//! Catalog text for the Projects section's status and error lines.

use super::model::{MissingDetail, ProbeReason, ProjectScanLimit};
use sqlly_retrieval::{ProjectField, ProjectNameKind, ProjectProblem};
/// Catalog text for a status or error key with its `{value}` value. Each
/// arm names its key so the placeholder contract is checked per message.
pub(super) fn status_line_text(key: &str, value: &str) -> String {
    match key {
        "lance.projects.loaded" => {
            crate::localization::format("lance.projects.loaded", &[("value", value)])
        }
        "lance.projects.saved" => {
            crate::localization::format("lance.projects.saved", &[("value", value)])
        }
        "lance.projects.exported" => {
            crate::localization::format("lance.projects.exported", &[("value", value)])
        }
        _ => crate::localization::text(key),
    }
}

/// Catalog text for a status or error key with its `{detail}` value. Each
/// arm names its key so the placeholder contract is checked per message.
pub(super) fn error_line_text(key: &str, detail: &str) -> String {
    match key {
        "lance.projects.manifest_unreadable" => {
            crate::localization::format("lance.projects.manifest_unreadable", &[("detail", detail)])
        }
        "lance.projects.manifest_missing" => {
            crate::localization::format("lance.projects.manifest_missing", &[("detail", detail)])
        }
        "lance.projects.manifest_invalid" => {
            crate::localization::format("lance.projects.manifest_invalid", &[("detail", detail)])
        }
        "lance.projects.scan_failed" => {
            crate::localization::format("lance.projects.scan_failed", &[("detail", detail)])
        }
        "lance.projects.open_failed" => {
            crate::localization::format("lance.projects.open_failed", &[("detail", detail)])
        }
        "lance.projects.save_failed" => {
            crate::localization::format("lance.projects.save_failed", &[("detail", detail)])
        }
        "lance.projects.create_failed" => {
            crate::localization::format("lance.projects.create_failed", &[("detail", detail)])
        }
        "lance.projects.create_exists" => {
            crate::localization::format("lance.projects.create_exists", &[("detail", detail)])
        }
        "lance.projects.export_failed" => {
            crate::localization::format("lance.projects.export_failed", &[("detail", detail)])
        }
        "lance.projects.export_exists" => {
            crate::localization::format("lance.projects.export_exists", &[("detail", detail)])
        }
        _ => crate::localization::text(key),
    }
}

/// Localized description of a project directory scan or export limit.
pub(super) fn scan_limit_text(limit: ProjectScanLimit) -> String {
    match limit {
        ProjectScanLimit::TooManyFiles { max_files } => crate::localization::format(
            "lance.projects.too_many_files",
            &[("max_files", &crate::localization::count(max_files))],
        ),
        ProjectScanLimit::TooManyBytes { max_bytes } => crate::localization::format(
            "lance.projects.too_many_bytes",
            &[("max_bytes", &crate::localization::count(max_bytes))],
        ),
    }
}

/// Why a project manifest is invalid, in the active language.
pub(super) fn project_problem_text(problem: &ProjectProblem) -> String {
    use crate::localization::{format, text};
    match problem {
        ProjectProblem::NotAProject { schema } => format(
            "lance.projects.problem.not_a_project",
            &[("schema", schema)],
        ),
        ProjectProblem::EnvironmentSetsConnection {
            environment,
            parameter,
        } => format(
            "lance.projects.problem.environment_sets_connection",
            &[("environment", environment), ("parameter", parameter)],
        ),
        ProjectProblem::EnvironmentSetsUndeclared {
            environment,
            parameter,
        } => format(
            "lance.projects.problem.environment_sets_undeclared",
            &[("environment", environment), ("parameter", parameter)],
        ),
        ProjectProblem::ExperimentOtherDataset { experiment } => format(
            "lance.projects.problem.experiment_other_dataset",
            &[("experiment", experiment)],
        ),
        ProjectProblem::ExperimentVersionMismatch {
            experiment,
            frozen,
            pinned,
        } => format(
            "lance.projects.problem.experiment_version_mismatch",
            &[
                ("experiment", experiment.clone()),
                ("frozen", frozen.to_string()),
                ("pinned", pinned.to_string()),
            ],
        ),
        ProjectProblem::SuiteOtherDataset { suite } => format(
            "lance.projects.problem.suite_other_dataset",
            &[("suite", suite)],
        ),
        ProjectProblem::SuiteReplayMismatch { suite } => format(
            "lance.projects.problem.suite_replay_mismatch",
            &[("suite", suite)],
        ),
        ProjectProblem::BundleReplacesManifest => {
            text("lance.projects.problem.bundle_replaces_manifest")
        }
        ProjectProblem::BundleInvalidSha256 { path } => format(
            "lance.projects.problem.bundle_invalid_sha256",
            &[("path", path)],
        ),
        ProjectProblem::BundleListedTwice { path } => format(
            "lance.projects.problem.bundle_listed_twice",
            &[("path", path)],
        ),
        ProjectProblem::DatasetConnectionNotParameter { alias, connection } => format(
            "lance.projects.problem.dataset_connection_not_parameter",
            &[("alias", alias), ("connection", connection)],
        ),
        ProjectProblem::DatasetNotPinned { alias } => format(
            "lance.projects.problem.dataset_not_pinned",
            &[("alias", alias)],
        ),
        ProjectProblem::DatasetTableParameter { alias, parameter } => format(
            "lance.projects.problem.dataset_table_parameter",
            &[("alias", alias), ("parameter", parameter)],
        ),
        ProjectProblem::UnknownDataset { item, alias } => format(
            "lance.projects.problem.unknown_dataset",
            &[("item", item), ("alias", alias)],
        ),
        ProjectProblem::MachineSpecificConnection { item, expected } => format(
            "lance.projects.problem.machine_specific_connection",
            &[("item", item), ("expected", expected)],
        ),
        ProjectProblem::NotPinnedReference { item } => format(
            "lance.projects.problem.not_pinned_reference",
            &[("item", item)],
        ),
        ProjectProblem::InvalidName { kind, name } => format(
            "lance.projects.problem.invalid_name",
            &[
                (
                    "kind",
                    text(match kind {
                        ProjectNameKind::Parameter => "lance.projects.problem_name.parameter",
                        ProjectNameKind::Environment => "lance.projects.problem_name.environment",
                        ProjectNameKind::DatasetAlias => {
                            "lance.projects.problem_name.dataset_alias"
                        }
                    }),
                ),
                ("name", name.clone()),
            ],
        ),
        ProjectProblem::InvalidBundlePath { path } => format(
            "lance.projects.problem.invalid_bundle_path",
            &[("path", path)],
        ),
        ProjectProblem::Empty { field } => format(
            "lance.projects.problem.empty",
            &[(
                "field",
                text(match field {
                    ProjectField::ProjectName => "lance.projects.problem_field.project_name",
                    ProjectField::NoteTitle => "lance.projects.problem_field.note_title",
                    ProjectField::BundleContent => "lance.projects.problem_field.bundle_content",
                    ProjectField::DatasetTag => "lance.projects.problem_field.dataset_tag",
                    ProjectField::DatasetTable => "lance.projects.problem_field.dataset_table",
                }),
            )],
        ),
    }
}

/// The detail cell of a missing dependency, built from typed data.
pub(super) fn missing_detail_text(detail: MissingDetail) -> String {
    match detail {
        MissingDetail::None | MissingDetail::HeadVersion(None) => String::new(),
        MissingDetail::Reason(reason) => reason,
        MissingDetail::Probe(reason) => probe_reason_text(&reason),
        MissingDetail::HeadVersion(Some(head)) => head_version_text(head),
        MissingDetail::Fingerprint { expected, actual } => {
            let actual = actual
                .unwrap_or_else(|| crate::localization::text("lance.projects.fingerprint_unknown"));
            fingerprint_text(&expected, &actual)
        }
    }
}

fn probe_reason_text(reason: &ProbeReason) -> String {
    use crate::localization::{format, text};
    match reason {
        ProbeReason::NotChecked => text("lance.projects.probe_not_checked"),
        ProbeReason::NoSavedConnection { connection } => format(
            "lance.projects.probe_no_saved_connection",
            &[("connection", connection)],
        ),
        ProbeReason::NotLance { name } => {
            format("lance.projects.probe_not_lance", &[("name", name)])
        }
        ProbeReason::BranchMissing { branch } => {
            format("lance.projects.probe_branch_missing", &[("branch", branch)])
        }
        ProbeReason::PinNeeded => text("lance.projects.probe_pin_needed"),
        ProbeReason::TagsUnavailable => text("lance.projects.probe_tags_unavailable"),
    }
}

fn head_version_text(head: u64) -> String {
    crate::localization::format("lance.projects.head_version_detail", &[("version", head)])
}

fn fingerprint_text(expected: &str, actual: &str) -> String {
    crate::localization::format(
        "lance.projects.fingerprint_detail",
        &[("expected", expected), ("actual", actual)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_problems_read_in_the_app_language() {
        let _german = crate::localization::test_language(sqlly_i18n::Language::German);
        let problems = [
            ProjectProblem::DatasetNotPinned {
                alias: "chunks".into(),
            },
            ProjectProblem::InvalidName {
                kind: ProjectNameKind::DatasetAlias,
                name: "a b".into(),
            },
            ProjectProblem::Empty {
                field: ProjectField::DatasetTable,
            },
            ProjectProblem::ExperimentVersionMismatch {
                experiment: "e".into(),
                frozen: 3,
                pinned: 4,
            },
        ];
        for problem in &problems {
            let text = project_problem_text(problem);
            assert!(!text.starts_with("lance.") && !text.contains('{'), "{text}");
            assert_ne!(text, problem.english(), "{text}");
        }
        assert!(project_problem_text(&problems[0]).contains("chunks"));
    }
}
