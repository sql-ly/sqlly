//! Why a project manifest is invalid, as data. The error's text stays the
//! English sentence the CLI and tests read; a UI words the problem from its
//! fields in its own language.

/// A name in the manifest that must use letters, digits, '-', '_' or '.'.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectNameKind {
    Parameter,
    Environment,
    DatasetAlias,
}

/// A manifest field that must not be empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectField {
    ProjectName,
    NoteTitle,
    BundleContent,
    DatasetTag,
    DatasetTable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectProblem {
    NotAProject {
        schema: String,
    },
    EnvironmentSetsConnection {
        environment: String,
        parameter: String,
    },
    EnvironmentSetsUndeclared {
        environment: String,
        parameter: String,
    },
    ExperimentOtherDataset {
        experiment: String,
    },
    ExperimentVersionMismatch {
        experiment: String,
        frozen: u64,
        pinned: u64,
    },
    SuiteOtherDataset {
        suite: String,
    },
    SuiteReplayMismatch {
        suite: String,
    },
    BundleReplacesManifest,
    BundleInvalidSha256 {
        path: String,
    },
    BundleListedTwice {
        path: String,
    },
    DatasetConnectionNotParameter {
        alias: String,
        connection: String,
    },
    DatasetNotPinned {
        alias: String,
    },
    DatasetTableParameter {
        alias: String,
        parameter: String,
    },
    UnknownDataset {
        item: String,
        alias: String,
    },
    MachineSpecificConnection {
        item: String,
        expected: String,
    },
    NotPinnedReference {
        item: String,
    },
    InvalidName {
        kind: ProjectNameKind,
        name: String,
    },
    InvalidBundlePath {
        path: String,
    },
    Empty {
        field: ProjectField,
    },
}

impl ProjectNameKind {
    fn english(self) -> &'static str {
        match self {
            Self::Parameter => "parameter",
            Self::Environment => "environment",
            Self::DatasetAlias => "dataset alias",
        }
    }
}

impl ProjectField {
    fn english(self) -> &'static str {
        match self {
            Self::ProjectName => "project name",
            Self::NoteTitle => "note title",
            Self::BundleContent => "bundle file content declaration",
            Self::DatasetTag => "dataset tag",
            Self::DatasetTable => "dataset table",
        }
    }
}

impl ProjectProblem {
    pub fn english(&self) -> String {
        match self {
            Self::NotAProject { schema } => format!("not a retrieval project (`{schema}`)"),
            Self::EnvironmentSetsConnection {
                environment,
                parameter,
            } => format!(
                "environment `{environment}` sets connection parameter `{parameter}`; connections are bound locally"
            ),
            Self::EnvironmentSetsUndeclared {
                environment,
                parameter,
            } => format!("environment `{environment}` sets undeclared parameter `{parameter}`"),
            Self::ExperimentOtherDataset { experiment } => {
                format!("experiment `{experiment}` targets another dataset")
            }
            Self::ExperimentVersionMismatch {
                experiment,
                frozen,
                pinned,
            } => format!(
                "experiment `{experiment}` was frozen at version {frozen} but the project pins {pinned}"
            ),
            Self::SuiteOtherDataset { suite } => {
                format!("suite `{suite}` has queries for another dataset")
            }
            Self::SuiteReplayMismatch { suite } => {
                format!("suite `{suite}` replay bundle was frozen from a different suite")
            }
            Self::BundleReplacesManifest => "a bundle file cannot replace the manifest".to_owned(),
            Self::BundleInvalidSha256 { path } => {
                format!("bundle file `{path}` has an invalid SHA-256")
            }
            Self::BundleListedTwice { path } => format!("bundle file `{path}` is listed twice"),
            Self::DatasetConnectionNotParameter { alias, connection } => format!(
                "dataset `{alias}` must name a declared connection parameter, not `{connection}`"
            ),
            Self::DatasetNotPinned { alias } => {
                format!("dataset `{alias}` is not pinned; projects pin a version or tag")
            }
            Self::DatasetTableParameter { alias, parameter } => {
                format!("dataset `{alias}` table refers to undeclared text parameter `{parameter}`")
            }
            Self::UnknownDataset { item, alias } => {
                format!("`{item}` refers to unknown dataset `{alias}`")
            }
            Self::MachineSpecificConnection { item, expected } => {
                format!("`{item}` stores a machine-specific connection; use `{expected}`")
            }
            Self::NotPinnedReference { item } => {
                format!("`{item}` does not use the project's pinned dataset reference")
            }
            Self::InvalidName { kind, name } => format!(
                "{} name `{name}` must use letters, digits, '-', '_' or '.'",
                kind.english()
            ),
            Self::InvalidBundlePath { path } => format!(
                "bundle path `{path}` must be relative, forward-slash and stay inside the project"
            ),
            Self::Empty { field } => format!("{} must not be empty", field.english()),
        }
    }
}
