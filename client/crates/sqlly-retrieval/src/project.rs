//! Portable retrieval projects (WOW-10): a versioned manifest of saved
//! searches, experiments, regression suites, pinned dataset references and
//! notes, serialized deterministically so it diffs cleanly in git.
//!
//! Projects are references-only by default. Every dataset is pinned to a
//! version or tag; connections are named parameters bound on the opening
//! machine, so no connection ID, path or credential is stored. Opening never
//! substitutes the current head for a missing pinned version.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::{Result, RetrievalError};
use crate::evaluation::EvaluationSuite;
use crate::id::{ConnectionId, DatasetId, ProjectId};
use crate::lab::ExperimentPreset;
use crate::model::{DatasetRef, DatasetSelector, SearchConfig};
use crate::replay::ReplayBundle;

#[path = "project_open.rs"]
mod open;
#[path = "project_problem.rs"]
mod problem;
pub use problem::{ProjectField, ProjectNameKind, ProjectProblem};
#[path = "project_scan.rs"]
mod scan;
pub use open::*;
pub use scan::*;

pub const PROJECT_SCHEMA: &str = "sqlly.retrieval_project";
pub const PROJECT_SCHEMA_VERSION: u32 = 1;
pub const PROJECT_MANIFEST_FILE: &str = "sqlly-retrieval-project.json";
/// Prefix of a portable connection reference: `param:<parameter name>`.
pub const CONNECTION_PARAMETER_PREFIX: &str = "param:";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectManifest {
    pub schema: String,
    pub schema_version: u32,
    pub project_id: ProjectId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Connection parameters each machine binds at open time.
    pub parameters: BTreeMap<String, ProjectParameter>,
    /// Named environments: non-secret default values for parameters other
    /// than connections (for example a table name per environment).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environments: BTreeMap<String, BTreeMap<String, String>>,
    pub datasets: BTreeMap<String, ProjectDataset>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub saved_searches: BTreeMap<String, ProjectSearch>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub experiments: BTreeMap<String, ProjectExperiment>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub suites: BTreeMap<String, ProjectSuite>,
    /// Markdown notes, keyed by title.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub notes: BTreeMap<String, String>,
    /// Optional explicitly selected sample files. `None` = references only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_bundle: Option<SampleBundle>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectParameter {
    pub description: String,
    pub kind: ParameterKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterKind {
    /// Bound to a local connection; never stored in the project.
    Connection,
    Text,
}

/// A dataset pinned to a version or tag. `connection` names a connection
/// parameter; `table` may be `${param}` to take its value from a parameter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDataset {
    pub dataset_id: DatasetId,
    pub connection: String,
    pub table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub pin: DatasetSelector,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSearch {
    pub dataset: String,
    pub config: SearchConfig,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectExperiment {
    pub dataset: String,
    pub preset: ExperimentPreset,
}

/// A regression suite, optionally with frozen runs for offline replay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSuite {
    pub dataset: String,
    pub suite: EvaluationSuite,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<ReplayBundle>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SampleBundle {
    pub files: Vec<BundleFile>,
}

/// A file the user explicitly chose to ship with the project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleFile {
    /// Relative, forward-slash path inside the project directory.
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    /// What the file contains, as declared by the exporter.
    pub content: String,
}

impl ProjectManifest {
    pub fn new(project_id: ProjectId, name: impl Into<String>) -> Self {
        Self {
            schema: PROJECT_SCHEMA.into(),
            schema_version: PROJECT_SCHEMA_VERSION,
            project_id,
            name: name.into(),
            description: None,
            parameters: BTreeMap::new(),
            environments: BTreeMap::new(),
            datasets: BTreeMap::new(),
            saved_searches: BTreeMap::new(),
            experiments: BTreeMap::new(),
            suites: BTreeMap::new(),
            notes: BTreeMap::new(),
            sample_bundle: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema != PROJECT_SCHEMA {
            return Err(invalid(ProjectProblem::NotAProject {
                schema: self.schema.clone(),
            }));
        }
        if self.schema_version != PROJECT_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "retrieval project",
                expected: PROJECT_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.project_id.validate("project ID")?;
        nonempty(&self.name, ProjectField::ProjectName)?;
        for name in self.parameters.keys() {
            validate_name(name, ProjectNameKind::Parameter)?;
        }
        for (environment, values) in &self.environments {
            validate_name(environment, ProjectNameKind::Environment)?;
            for name in values.keys() {
                match self.parameters.get(name) {
                    Some(parameter) if parameter.kind == ParameterKind::Text => {}
                    Some(_) => {
                        return Err(invalid(ProjectProblem::EnvironmentSetsConnection {
                            environment: environment.clone(),
                            parameter: name.clone(),
                        }));
                    }
                    None => {
                        return Err(invalid(ProjectProblem::EnvironmentSetsUndeclared {
                            environment: environment.clone(),
                            parameter: name.clone(),
                        }));
                    }
                }
            }
        }
        for (alias, dataset) in &self.datasets {
            validate_name(alias, ProjectNameKind::DatasetAlias)?;
            self.validate_dataset(alias, dataset)?;
        }
        for (name, search) in &self.saved_searches {
            let dataset = self.dataset_for(name, &search.dataset)?;
            search.config.validate()?;
            self.portable_ref(name, &search.config.dataset, dataset, true)?;
        }
        for (name, experiment) in &self.experiments {
            let dataset = self.dataset_for(name, &experiment.dataset)?;
            experiment.preset.validate()?;
            let spec = experiment.preset.spec();
            if spec.resolved_dataset().id != dataset.dataset_id {
                return Err(invalid(ProjectProblem::ExperimentOtherDataset {
                    experiment: name.clone(),
                }));
            }
            if let DatasetSelector::Version(version) = dataset.pin
                && spec.resolved_dataset().version != version
            {
                return Err(invalid(ProjectProblem::ExperimentVersionMismatch {
                    experiment: name.clone(),
                    frozen: spec.resolved_dataset().version,
                    pinned: version,
                }));
            }
            for lane in spec.lanes().values() {
                for config in lane.configs().values() {
                    // Experiments freeze the resolved version into each config.
                    self.portable_ref(name, &config.dataset, dataset, false)?;
                }
            }
        }
        for (name, suite) in &self.suites {
            let dataset = self.dataset_for(name, &suite.dataset)?;
            suite.suite.validate()?;
            if suite
                .suite
                .queries
                .iter()
                .any(|query| query.dataset != dataset.dataset_id)
            {
                return Err(invalid(ProjectProblem::SuiteOtherDataset {
                    suite: name.clone(),
                }));
            }
            if let Some(replay) = &suite.replay {
                replay.validate()?;
                if replay.suite != suite.suite {
                    return Err(invalid(ProjectProblem::SuiteReplayMismatch {
                        suite: name.clone(),
                    }));
                }
            }
        }
        for title in self.notes.keys() {
            nonempty(title, ProjectField::NoteTitle)?;
        }
        if let Some(bundle) = &self.sample_bundle {
            let mut paths = BTreeSet::new();
            for file in &bundle.files {
                validate_bundle_path(&file.path)?;
                if file.path == PROJECT_MANIFEST_FILE {
                    return Err(invalid(ProjectProblem::BundleReplacesManifest));
                }
                if file.sha256.len() != 64 || !file.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(invalid(ProjectProblem::BundleInvalidSha256 {
                        path: file.path.clone(),
                    }));
                }
                nonempty(&file.content, ProjectField::BundleContent)?;
                if !paths.insert(file.path.as_str()) {
                    return Err(invalid(ProjectProblem::BundleListedTwice {
                        path: file.path.clone(),
                    }));
                }
            }
        }
        Ok(())
    }

    fn validate_dataset(&self, alias: &str, dataset: &ProjectDataset) -> Result<()> {
        dataset.dataset_id.validate("project dataset ID")?;
        match self.parameters.get(&dataset.connection) {
            Some(parameter) if parameter.kind == ParameterKind::Connection => {}
            _ => {
                return Err(invalid(ProjectProblem::DatasetConnectionNotParameter {
                    alias: alias.to_owned(),
                    connection: dataset.connection.clone(),
                }));
            }
        }
        match &dataset.pin {
            DatasetSelector::Head => {
                return Err(invalid(ProjectProblem::DatasetNotPinned {
                    alias: alias.to_owned(),
                }));
            }
            DatasetSelector::Tag(tag) => nonempty(tag, ProjectField::DatasetTag)?,
            DatasetSelector::Version(_) => {}
        }
        nonempty(&dataset.table, ProjectField::DatasetTable)?;
        if let Some(parameter) = table_parameter(&dataset.table)
            && self.parameters.get(parameter).map(|p| p.kind) != Some(ParameterKind::Text)
        {
            return Err(invalid(ProjectProblem::DatasetTableParameter {
                alias: alias.to_owned(),
                parameter: parameter.to_owned(),
            }));
        }
        Ok(())
    }

    fn dataset_for(&self, item: &str, alias: &str) -> Result<&ProjectDataset> {
        self.datasets.get(alias).ok_or_else(|| {
            invalid(ProjectProblem::UnknownDataset {
                item: item.to_owned(),
                alias: alias.to_owned(),
            })
        })
    }

    /// Stored configs must point at the project dataset through the portable
    /// `param:` connection form and the same pin.
    fn portable_ref(
        &self,
        item: &str,
        stored: &DatasetRef,
        dataset: &ProjectDataset,
        same_pin: bool,
    ) -> Result<()> {
        let expected = format!("{CONNECTION_PARAMETER_PREFIX}{}", dataset.connection);
        if stored.connection_id.as_str() != expected {
            return Err(invalid(ProjectProblem::MachineSpecificConnection {
                item: item.to_owned(),
                expected,
            }));
        }
        if stored.id != dataset.dataset_id || (same_pin && stored.selector != dataset.pin) {
            return Err(invalid(ProjectProblem::NotPinnedReference {
                item: item.to_owned(),
            }));
        }
        Ok(())
    }

    /// Deterministic JSON: sorted maps, fixed field order, two-space indent,
    /// LF line endings and a trailing newline.
    pub fn to_canonical_json(&self) -> Result<String> {
        self.validate()?;
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let manifest: Self = serde_json::from_str(json)?;
        manifest.validate()?;
        Ok(manifest)
    }
}

/// The portable form of a dataset reference for a project: the connection
/// is replaced by `param:<parameter>`.
pub fn portable_dataset_ref(dataset: &DatasetRef, connection_parameter: &str) -> DatasetRef {
    let mut portable = dataset.clone();
    portable.connection_id = ConnectionId::from(format!(
        "{CONNECTION_PARAMETER_PREFIX}{connection_parameter}"
    ));
    portable
}

pub(crate) fn table_parameter(table: &str) -> Option<&str> {
    table.strip_prefix("${")?.strip_suffix('}')
}

fn validate_name(name: &str, kind: ProjectNameKind) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(invalid(ProjectProblem::InvalidName {
            kind,
            name: name.to_owned(),
        }));
    }
    Ok(())
}

fn validate_bundle_path(path: &str) -> Result<()> {
    let bad = path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains(':')
        || path.contains('\0')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..");
    if bad {
        return Err(invalid(ProjectProblem::InvalidBundlePath {
            path: path.to_owned(),
        }));
    }
    Ok(())
}

fn nonempty(value: &str, field: ProjectField) -> Result<()> {
    if value.trim().is_empty() {
        return Err(invalid(ProjectProblem::Empty { field }));
    }
    Ok(())
}

fn invalid(problem: ProjectProblem) -> RetrievalError {
    RetrievalError::InvalidProject(problem)
}
