//! Document schema version migration registry (Spec §11).
//!
//! Compatibility policy:
//! - Independent container, document schema, and protocol versions.
//! - Migrations are pure sequential functions (`v -> v + 1`) over decoded JSON
//!   document values; failures never mutate or overwrite the caller's original.
//! - Opening an older schema version produces a migrated copy marked with
//!   `backup_required = true` so callers upgrade persisted files only after
//!   creating a backup.
//! - Opening a newer unsupported major version returns an explicit error
//!   ([`IoError::UnsupportedFormatVersion`]) with no data loss; callers that
//!   want to display a read-only preview of safe header fields can use
//!   [`inspect_future_document`].

use serde_json::Value;
use sqlly_diagram_model::FORMAT_VERSION;

use crate::IoError;

/// The current canonical document schema version supported by this build.
pub const CURRENT_FORMAT_VERSION: u32 = FORMAT_VERSION;

/// One pure sequential migration step from `from_version` to `to_version`
/// (`to_version == from_version + 1`).
#[derive(Copy, Clone, Debug)]
pub struct MigrationStep {
    /// Schema version before this step.
    pub from_version: u32,
    /// Schema version after this step (must equal `from_version + 1`).
    pub to_version: u32,
    /// Human-readable summary of what the step transforms.
    pub description: &'static str,
    /// Pure transformation over the decoded JSON document value.
    pub apply: fn(Value) -> Result<Value, IoError>,
}

/// Audit record of one migration step that ran during [`migrate_document_value`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MigrationStepRecord {
    /// Schema version before the step.
    pub from_version: u32,
    /// Schema version after the step.
    pub to_version: u32,
    /// Human-readable summary of the step.
    pub description: &'static str,
}

/// Result of running a decoded document value through the migration pipeline.
#[derive(Clone, PartialEq, Debug)]
pub struct MigrationOutcome {
    /// The migrated JSON document value at `target_version`.
    pub value: Value,
    /// Original `format_version` declared by the input document.
    pub original_version: u32,
    /// Target `format_version` reached by the pipeline.
    pub target_version: u32,
    /// Ordered list of sequential steps applied (empty when no migration ran).
    pub steps_applied: Vec<MigrationStepRecord>,
    /// `true` when at least one migration step ran.
    pub migrated: bool,
    /// `true` when callers must write a backup before saving the upgraded copy
    /// back over the original file (Spec §11).
    pub backup_required: bool,
    /// `true` when the caller should open the document in read-only mode until
    /// the user confirms an upgrade.
    pub read_only_recommended: bool,
}

/// Read-only metadata extracted from a future-major document whose full schema
/// this build cannot safely mutate.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FutureDocumentPreview {
    /// The unsupported format version found in the document.
    pub format_version: u32,
    /// Document id, when readable as a string.
    pub id: Option<String>,
    /// Document name, when readable as a string.
    pub name: Option<String>,
    /// Dialect identifier, when readable as a string.
    pub dialect: Option<String>,
    /// Always `true`: future-major documents must never be overwritten by an
    /// older build.
    pub read_only: bool,
}

/// Ordered registry of pure sequential document migrations.
#[derive(Clone, Debug, Default)]
pub struct MigrationRegistry {
    steps: Vec<MigrationStep>,
}

impl MigrationRegistry {
    /// An empty migration registry (primarily for tests constructing synthetic
    /// version chains).
    #[must_use]
    pub const fn new() -> Self {
        Self { steps: Vec::new() }
    }

    /// The built-in migration registry for all shipped document versions up to
    /// [`CURRENT_FORMAT_VERSION`].
    ///
    /// Format version 1 is the earliest shipped version, so the built-in chain
    /// currently starts at v1 and has no pre-v1 steps.
    #[must_use]
    pub fn default_registry() -> Self {
        Self::new()
    }

    /// Registers a sequential migration step (`to_version == from_version + 1`).
    ///
    /// # Errors
    ///
    /// Returns [`IoError::MigrationFailed`] if the step is not sequential or
    /// duplicates an existing `from_version`.
    pub fn register(&mut self, step: MigrationStep) -> Result<(), IoError> {
        if step.to_version != step.from_version.saturating_add(1) {
            return Err(IoError::MigrationFailed {
                from: step.from_version,
                to: step.to_version,
                message: format!(
                    "migration step must advance by exactly 1 version (got {} -> {})",
                    step.from_version, step.to_version
                ),
            });
        }
        if self
            .steps
            .iter()
            .any(|existing| existing.from_version == step.from_version)
        {
            return Err(IoError::MigrationFailed {
                from: step.from_version,
                to: step.to_version,
                message: format!(
                    "duplicate migration registered for version {}",
                    step.from_version
                ),
            });
        }
        self.steps.push(step);
        self.steps.sort_by_key(|s| s.from_version);
        Ok(())
    }

    /// All registered steps, sorted by `from_version`.
    #[must_use]
    pub fn steps(&self) -> &[MigrationStep] {
        &self.steps
    }

    fn step_from(&self, version: u32) -> Option<&MigrationStep> {
        self.steps.iter().find(|s| s.from_version == version)
    }
}

/// Migrates a decoded document JSON value from `from_version` to
/// `target_version` using the built-in [`MigrationRegistry::default_registry`].
///
/// - `from_version == target_version`: returns the value unchanged with
///   `migrated = false` and `backup_required = false`.
/// - `from_version > target_version`: fails with
///   [`IoError::UnsupportedFormatVersion`] (future major version; never
///   downgraded or silently truncated).
/// - `from_version < target_version`: applies registered sequential steps one
///   by one (`v -> v + 1`), updating `format_version` at each step and marking
///   `migrated = true`, `backup_required = true`.
pub fn migrate_document_value(
    from_version: u32,
    target_version: u32,
    value: Value,
) -> Result<MigrationOutcome, IoError> {
    let registry = MigrationRegistry::default_registry();
    migrate_document_value_with_registry(&registry, from_version, target_version, value)
}

/// Same as [`migrate_document_value`], using an explicit [`MigrationRegistry`].
pub fn migrate_document_value_with_registry(
    registry: &MigrationRegistry,
    from_version: u32,
    target_version: u32,
    value: Value,
) -> Result<MigrationOutcome, IoError> {
    if from_version > target_version {
        return Err(IoError::UnsupportedFormatVersion {
            found: from_version,
            supported: target_version,
        });
    }
    if from_version == target_version {
        return Ok(MigrationOutcome {
            value,
            original_version: from_version,
            target_version,
            steps_applied: Vec::new(),
            migrated: false,
            backup_required: false,
            read_only_recommended: false,
        });
    }

    let mut current_version = from_version;
    let mut current_value = value;
    let mut steps_applied = Vec::new();

    while current_version < target_version {
        let Some(step) = registry.step_from(current_version) else {
            return Err(IoError::UnsupportedFormatVersion {
                found: from_version,
                supported: target_version,
            });
        };
        let mut next_value = (step.apply)(current_value)?;
        if let Some(obj) = next_value.as_object_mut() {
            obj.insert("format_version".to_string(), Value::from(step.to_version));
        }
        steps_applied.push(MigrationStepRecord {
            from_version: step.from_version,
            to_version: step.to_version,
            description: step.description,
        });
        current_version = step.to_version;
        current_value = next_value;
    }

    Ok(MigrationOutcome {
        value: current_value,
        original_version: from_version,
        target_version,
        steps_applied,
        migrated: true,
        backup_required: true,
        read_only_recommended: true,
    })
}

/// Safely extracts basic read-only metadata from a future-major JSON document
/// so the UI can explain why the file cannot be edited in this build.
#[must_use]
pub fn inspect_future_document(value: &Value) -> Option<FutureDocumentPreview> {
    let obj = value.as_object()?;
    let version = obj.get("format_version")?.as_u64()?;
    let format_version = u32::try_from(version).ok()?;
    if format_version <= CURRENT_FORMAT_VERSION {
        return None;
    }
    Some(FutureDocumentPreview {
        format_version,
        id: obj.get("id").and_then(Value::as_str).map(str::to_string),
        name: obj.get("name").and_then(Value::as_str).map(str::to_string),
        dialect: obj
            .get("dialect")
            .and_then(Value::as_str)
            .map(str::to_string),
        read_only: true,
    })
}
