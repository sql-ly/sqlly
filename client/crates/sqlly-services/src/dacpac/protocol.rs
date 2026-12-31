//! The wire contract with `client/apps/dacfx-host/src/Protocol.cs`. The two
//! ship together; [`VERSION`] guards against a stray mismatch.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::error::DacpacErrorKind;

pub(super) const VERSION: u32 = 3;

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Inspect,
    Extract,
    Plan,
    Publish,
    Compare,
    ExportBacpac,
    ImportBacpac,
}

/// Carries the password, so it has no `Debug`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Request {
    pub version: u32,
    pub operation: Operation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<Endpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_package: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_database_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract: Option<Extract>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy: Option<DeployOptions>,
    pub create_database: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_fingerprint: Option<String>,
    pub allow_destructive: bool,
    /// Plan and publish from a comparison, leaving out these differences.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export: Option<BacpacExport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import: Option<BacpacImport>,
}

impl Operation {
    /// Whether a run cut short may have left the server changed.
    pub fn writes_to_server(self) -> bool {
        matches!(self, Self::Publish | Self::ImportBacpac)
    }
}

impl Request {
    pub fn new(operation: Operation) -> Self {
        Self {
            version: VERSION,
            operation,
            package: None,
            database: None,
            target_package: None,
            script_database_name: None,
            extract: None,
            deploy: None,
            create_database: false,
            reviewed_fingerprint: None,
            allow_destructive: false,
            excluded: None,
            export: None,
            import: None,
        }
    }
}

/// Carries the password or token, so it has no `Debug`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Endpoint {
    pub host: String,
    pub port: u16,
    pub database: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    pub encrypt: bool,
    pub trust_server_certificate: bool,
    /// TDS 8.0; the certificate is then always checked.
    pub strict: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_name_in_certificate: Option<String>,
    pub connect_timeout_seconds: u64,
    pub application_name: String,
}

impl Endpoint {
    /// Every value that must never reach a message, a log or the screen.
    pub fn secrets(&self) -> Vec<String> {
        [&self.password, &self.access_token]
            .into_iter()
            .flatten()
            .filter(|secret| !secret.is_empty())
            .cloned()
            .collect()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Extract {
    pub output: PathBuf,
    pub working_file: PathBuf,
    pub overwrite: bool,
    pub application_name: String,
    pub application_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub ignore_permissions: bool,
    pub ignore_user_login_mappings: bool,
    pub ignore_extended_properties: bool,
    pub application_scoped_objects_only: bool,
    pub verify: bool,
    pub all_table_data: bool,
    pub tables: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BacpacExport {
    pub output: PathBuf,
    pub working_file: PathBuf,
    pub working_folder: PathBuf,
    pub overwrite: bool,
    pub tables: Vec<String>,
    pub verify: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BacpacImport {
    pub disable_indexes_while_loading: bool,
}

/// How a package is turned into changes. The defaults are the cautious ones:
/// nothing is dropped and a change that would lose rows stops the deployment.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeployOptions {
    pub block_on_possible_data_loss: bool,
    pub drop_objects_not_in_source: bool,
    /// With `drop_objects_not_in_source`: leave users, roles, permissions,
    /// certificates and keys in place.
    pub keep_security_objects: bool,
    pub include_transactional_scripts: bool,
    pub backup_before_changes: bool,
    pub ignore_permissions: bool,
    pub ignore_role_membership: bool,
    pub ignore_extended_properties: bool,
    pub ignore_whitespace: bool,
    pub ignore_comments: bool,
    pub ignore_column_order: bool,
    pub allow_incompatible_platform: bool,
    pub generate_smart_defaults: bool,
    /// Values for the package's SQLCMD variables.
    pub variables: BTreeMap<String, String>,
}

impl Default for DeployOptions {
    fn default() -> Self {
        Self {
            block_on_possible_data_loss: true,
            drop_objects_not_in_source: false,
            keep_security_objects: true,
            include_transactional_scripts: true,
            backup_before_changes: false,
            ignore_permissions: true,
            ignore_role_membership: true,
            ignore_extended_properties: false,
            ignore_whitespace: true,
            ignore_comments: false,
            ignore_column_order: false,
            allow_incompatible_platform: false,
            generate_smart_defaults: false,
            variables: BTreeMap::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(super) enum Event {
    Progress {
        message: String,
    },
    Message {
        severity: MessageSeverity,
        text: String,
    },
    Result {
        result: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    Error {
        kind: DacpacErrorKind,
        message: String,
        #[serde(default)]
        details: Vec<String>,
        #[serde(default)]
        changes_started: bool,
    },
}

#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MessageSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct PackageObject {
    #[serde(rename = "type")]
    pub object_type: String,
    pub name: String,
}

/// A schema-only DACPAC or a BACPAC that also holds table rows.
#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PackageKind {
    #[default]
    Dacpac,
    Bacpac,
}

/// One table's rows in a BACPAC: their size as stored, before compression.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TableData {
    pub name: String,
    pub bytes: u64,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PackageInfo {
    #[serde(default)]
    pub kind: PackageKind,
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub target_platform: String,
    pub compatibility_level: Option<u32>,
    pub collation: Option<String>,
    pub size_bytes: u64,
    pub checksum_verified: bool,
    pub contains_table_data: bool,
    /// BACPAC only: the rows counted while exporting, when they were recorded.
    #[serde(default)]
    pub row_count: Option<u64>,
    pub has_pre_deploy_script: bool,
    pub has_post_deploy_script: bool,
    /// SQLCMD variables a publish must give values for.
    pub variables: Vec<String>,
    pub objects: Vec<PackageObject>,
    /// BACPAC only: the tables whose rows it holds, largest first.
    #[serde(default)]
    pub data: Vec<TableData>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct ExtractResult {
    pub output: PathBuf,
    pub package: PackageInfo,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct PlanOperation {
    /// DacFx's verb: Create, Alter, Drop, Rename, TableRebuild, Refresh…
    pub action: String,
    #[serde(rename = "type")]
    pub object_type: String,
    pub name: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum RiskKind {
    /// Rows or column values can be lost.
    DataLoss,
    /// An object other than a table is dropped.
    Drop,
    /// A table is rebuilt by copying its rows.
    Rebuild,
    Warning,
}

impl RiskKind {
    /// Whether the user must confirm it before anything runs.
    pub fn is_destructive(self) -> bool {
        matches!(self, Self::DataLoss | Self::Drop)
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct PlanRisk {
    pub kind: RiskKind,
    #[serde(rename = "type")]
    pub object_type: String,
    pub name: String,
    /// DacFx's own sentence, when it wrote one.
    pub detail: Option<String>,
}

/// What an update would do, and the script that does it.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PlanResult {
    pub script: String,
    /// Azure SQL Database only: the statements that run in `master`.
    pub master_script: Option<String>,
    pub operations: Vec<PlanOperation>,
    pub risks: Vec<PlanRisk>,
    /// Identifies this exact script; a publish runs only the reviewed one.
    pub fingerprint: String,
    /// The package also runs its own SQL, which DacFx does not analyse.
    pub runs_custom_scripts: bool,
    /// Left-out changes that a kept change needs. While there are any the plan
    /// has no script and cannot be published.
    #[serde(default)]
    pub conflicts: Vec<SelectionConflict>,
    /// Made for chosen changes only: the package's own pre- and post-deployment
    /// scripts do not run.
    #[serde(default)]
    pub partial: bool,
}

/// A difference that could not be left out, and the kept ones that need it.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SelectionConflict {
    pub key: String,
    pub needed_by: Vec<String>,
}

impl PlanResult {
    pub fn is_empty(&self) -> bool {
        self.operations.is_empty() && !self.runs_custom_scripts
    }

    /// Whether the plan is a whole script that may be published.
    pub fn is_blocked(&self) -> bool {
        !self.conflicts.is_empty()
    }

    pub fn is_destructive(&self) -> bool {
        self.risks.iter().any(|risk| risk.kind.is_destructive())
    }

    pub fn destructive_risks(&self) -> impl Iterator<Item = &PlanRisk> {
        self.risks.iter().filter(|risk| risk.kind.is_destructive())
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PublishResult {
    pub created_database: bool,
    pub plan: PlanResult,
}

/// Seen from the target: `Add` exists only in the package.
#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum DifferenceAction {
    Add,
    Change,
    Delete,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct DifferenceDetail {
    pub action: DifferenceAction,
    #[serde(rename = "type")]
    pub object_type: String,
    pub name: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Difference {
    /// Names this difference the same way in every comparison of the same two
    /// schemas; a plan for chosen changes leaves out differences by key.
    pub key: String,
    pub action: DifferenceAction,
    #[serde(rename = "type")]
    pub object_type: String,
    pub name: String,
    pub source_script: Option<String>,
    pub target_script: Option<String>,
    pub details: Vec<DifferenceDetail>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct ComparisonResult {
    pub equal: bool,
    pub differences: Vec<Difference>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct BacpacExportResult {
    pub output: PathBuf,
    pub package: PackageInfo,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct BacpacImportResult {
    pub database: String,
    pub tables: Vec<TableData>,
}
