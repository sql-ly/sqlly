//! Opening a project on a machine: bind parameters, check every pinned
//! dataset through a caller-supplied resolver, and report what is missing.
//! A pinned version that no longer exists stays unbound; the head version is
//! shown for information only and is never substituted.

use super::*;

/// Values supplied on the opening machine. Connection parameters map to a
/// local connection ID; text parameters override environment defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectBindings {
    pub environment: Option<String>,
    pub values: BTreeMap<String, String>,
}

/// What the resolver found for one pinned dataset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DatasetAvailability {
    Available {
        version: u64,
        schema_fingerprint: Option<String>,
    },
    ConnectionUnavailable {
        reason: String,
    },
    TableMissing,
    PinnedVersionMissing {
        head_version: Option<u64>,
    },
    TagMissing,
    Unknown {
        reason: String,
    },
}

/// Looks a bound dataset up without changing it (implemented by the Lance
/// service layer; tests use a table).
pub trait DatasetResolver {
    fn resolve(
        &self,
        connection_id: &ConnectionId,
        table: &str,
        dataset: &ProjectDataset,
    ) -> DatasetAvailability;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MissingDependency {
    UnknownEnvironment {
        environment: String,
    },
    UnboundParameter {
        parameter: String,
    },
    UndeclaredBinding {
        parameter: String,
    },
    Dataset {
        alias: String,
        availability: DatasetAvailability,
    },
    SchemaChanged {
        alias: String,
        expected: String,
        actual: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundDataset {
    pub alias: String,
    /// The reference to execute against on this machine.
    pub dataset: DatasetRef,
    pub resolved_version: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectOpenReport {
    pub project_id: ProjectId,
    pub bound: BTreeMap<String, BoundDataset>,
    pub missing: Vec<MissingDependency>,
}

impl ProjectOpenReport {
    pub fn is_ready(&self) -> bool {
        self.missing.is_empty()
    }

    /// A saved search rebound to this machine's connection, or an error when
    /// its dataset is not bound.
    pub fn bind_search(&self, manifest: &ProjectManifest, name: &str) -> Result<SearchConfig> {
        let search = manifest.saved_searches.get(name).ok_or_else(|| {
            RetrievalError::InvalidDomain(format!("unknown saved search `{name}`"))
        })?;
        let bound = self.bound.get(&search.dataset).ok_or_else(|| {
            RetrievalError::InvalidDomain(format!(
                "saved search `{name}` needs dataset `{}`, which is not bound",
                search.dataset
            ))
        })?;
        let mut config = search.config.clone();
        config.dataset = bound.dataset.clone();
        Ok(config)
    }
}

pub fn open_project(
    manifest: &ProjectManifest,
    bindings: &ProjectBindings,
    resolver: &dyn DatasetResolver,
) -> Result<ProjectOpenReport> {
    manifest.validate()?;
    let mut missing = Vec::new();
    let mut values: BTreeMap<&str, &str> = BTreeMap::new();
    if let Some(environment) = &bindings.environment {
        match manifest.environments.get(environment) {
            Some(defaults) => {
                values.extend(defaults.iter().map(|(k, v)| (k.as_str(), v.as_str())));
            }
            None => missing.push(MissingDependency::UnknownEnvironment {
                environment: environment.clone(),
            }),
        }
    }
    for (name, value) in &bindings.values {
        if manifest.parameters.contains_key(name) {
            values.insert(name, value);
        } else {
            missing.push(MissingDependency::UndeclaredBinding {
                parameter: name.clone(),
            });
        }
    }
    values.retain(|_, value| !value.trim().is_empty());
    for name in manifest.parameters.keys() {
        if !values.contains_key(name.as_str()) {
            missing.push(MissingDependency::UnboundParameter {
                parameter: name.clone(),
            });
        }
    }

    let mut bound = BTreeMap::new();
    for (alias, dataset) in &manifest.datasets {
        let Some(connection) = values.get(dataset.connection.as_str()) else {
            continue;
        };
        let table = match table_parameter(&dataset.table) {
            Some(parameter) => match values.get(parameter) {
                Some(table) => (*table).to_owned(),
                None => continue,
            },
            None => dataset.table.clone(),
        };
        let connection_id = ConnectionId::from(*connection);
        match resolver.resolve(&connection_id, &table, dataset) {
            DatasetAvailability::Available {
                version,
                schema_fingerprint,
            } => {
                if let DatasetSelector::Version(pinned) = dataset.pin
                    && pinned != version
                {
                    // A resolver must not answer a pinned request with another
                    // version; treat it as missing rather than switching.
                    missing.push(MissingDependency::Dataset {
                        alias: alias.clone(),
                        availability: DatasetAvailability::PinnedVersionMissing {
                            head_version: Some(version),
                        },
                    });
                    continue;
                }
                if let Some(expected) = &dataset.schema_fingerprint
                    && schema_fingerprint.as_ref() != Some(expected)
                {
                    missing.push(MissingDependency::SchemaChanged {
                        alias: alias.clone(),
                        expected: expected.clone(),
                        actual: schema_fingerprint,
                    });
                    continue;
                }
                let mut reference = DatasetRef::new(
                    dataset.dataset_id.clone(),
                    connection_id,
                    table,
                    DatasetSelector::Version(version),
                );
                reference.namespace = dataset.namespace.clone();
                reference.branch = dataset.branch.clone();
                reference.schema_fingerprint = dataset.schema_fingerprint.clone();
                reference.format_version = dataset.format_version.clone();
                bound.insert(
                    alias.clone(),
                    BoundDataset {
                        alias: alias.clone(),
                        dataset: reference,
                        resolved_version: version,
                    },
                );
            }
            availability => missing.push(MissingDependency::Dataset {
                alias: alias.clone(),
                availability,
            }),
        }
    }
    Ok(ProjectOpenReport {
        project_id: manifest.project_id.clone(),
        bound,
        missing,
    })
}
