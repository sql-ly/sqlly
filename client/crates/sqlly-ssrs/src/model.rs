//! Catalog items and the settings a report server keeps beside them.

use crate::say;
use crate::text::Text;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum ItemKind {
    // The order is the order items are written in: whatever an item points at
    // comes before it.
    Folder,
    DataSource,
    DataSet,
    Resource,
    ReportPart,
    Report,
    PowerBiReport,
    ExcelWorkbook,
    Kpi,
    LinkedReport,
    MobileReport,
    ReportModel,
    #[default]
    Unknown,
}

impl ItemKind {
    pub const ALL: [ItemKind; 13] = [
        Self::Folder,
        Self::DataSource,
        Self::DataSet,
        Self::Resource,
        Self::ReportPart,
        Self::Report,
        Self::PowerBiReport,
        Self::ExcelWorkbook,
        Self::Kpi,
        Self::LinkedReport,
        Self::MobileReport,
        Self::ReportModel,
        Self::Unknown,
    ];

    /// `TypeName` in SOAP.
    pub fn from_soap(name: &str) -> Self {
        match name {
            "Folder" => Self::Folder,
            "DataSource" => Self::DataSource,
            "DataSet" => Self::DataSet,
            "Resource" => Self::Resource,
            "Component" => Self::ReportPart,
            "Report" => Self::Report,
            "LinkedReport" => Self::LinkedReport,
            "Model" => Self::ReportModel,
            "PowerBIReport" => Self::PowerBiReport,
            "ExcelWorkbook" => Self::ExcelWorkbook,
            "Kpi" => Self::Kpi,
            "MobileReport" => Self::MobileReport,
            _ => Self::Unknown,
        }
    }

    /// `Type` in REST, which differs from SOAP only for report models.
    pub fn from_rest(name: &str) -> Self {
        match name {
            "ReportModel" => Self::ReportModel,
            other => Self::from_soap(other),
        }
    }

    /// The name both APIs take when creating an item.
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Folder => "Folder",
            Self::DataSource => "DataSource",
            Self::DataSet => "DataSet",
            Self::Resource => "Resource",
            Self::ReportPart => "Component",
            Self::Report => "Report",
            Self::PowerBiReport => "PowerBIReport",
            Self::ExcelWorkbook => "ExcelWorkbook",
            Self::Kpi => "Kpi",
            Self::LinkedReport => "LinkedReport",
            Self::MobileReport => "MobileReport",
            Self::ReportModel => "Model",
            Self::Unknown => "Unknown",
        }
    }

    pub fn text(self) -> Text {
        match self {
            Self::Folder => say!("kinds.folder", "folder"),
            Self::DataSource => say!("kinds.data_source", "data source"),
            Self::DataSet => say!("kinds.dataset", "shared dataset"),
            Self::Resource => say!("kinds.resource", "resource"),
            Self::ReportPart => say!("kinds.report_part", "report part"),
            Self::Report => say!("kinds.report", "report"),
            Self::PowerBiReport => say!("kinds.power_bi", "Power BI report"),
            Self::ExcelWorkbook => say!("kinds.workbook", "Excel workbook"),
            Self::Kpi => say!("kinds.kpi", "KPI"),
            Self::LinkedReport => say!("kinds.linked_report", "linked report"),
            Self::MobileReport => say!("kinds.mobile_report", "mobile report"),
            Self::ReportModel => say!("kinds.report_model", "report model"),
            Self::Unknown => say!("kinds.unknown", "unknown kind"),
        }
    }

    /// Items with a definition this crate can carry between servers.
    pub fn can_transfer(self) -> bool {
        !matches!(self, Self::MobileReport | Self::ReportModel | Self::Unknown)
    }

    /// Only the REST API of 2017 and later knows these.
    pub fn is_rest_only(self) -> bool {
        matches!(self, Self::PowerBiReport | Self::ExcelWorkbook | Self::Kpi)
    }

    /// Items that own data source bindings, parameters and subscriptions.
    pub fn is_paginated(self) -> bool {
        matches!(self, Self::Report | Self::LinkedReport)
    }
}

/// One row of the server's catalog. Paths start with `/` and use `/`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogItem {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub path: String,
    pub kind: ItemKind,
    /// The server's own word for the kind; differs only when `kind` is unknown.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub type_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

impl CatalogItem {
    pub fn new(path: impl Into<String>, kind: ItemKind) -> Self {
        Self {
            path: path.into(),
            kind,
            type_name: kind.wire_name().to_owned(),
            ..Self::default()
        }
    }

    pub fn name(&self) -> &str {
        item_name(&self.path)
    }

    pub fn parent(&self) -> &str {
        parent_path(&self.path)
    }
}

pub fn item_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The containing folder; `/` for items in the root and for the root itself.
pub fn parent_path(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(at) => &path[..at],
    }
}

pub fn join_path(parent: &str, name: &str) -> String {
    if parent == "/" || parent.is_empty() {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

/// Report servers compare paths without regard to case.
pub fn path_key(path: &str) -> String {
    path.to_lowercase()
}

pub fn is_under(path: &str, folder: &str) -> bool {
    let (path, folder) = (path_key(path), path_key(folder.trim_end_matches('/')));
    folder.is_empty() || path == folder || path.starts_with(&format!("{folder}/"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialRetrieval {
    /// The reader is asked each time.
    Prompt,
    /// Saved on the report server, which never gives the password back.
    Store,
    /// The reader's own Windows account.
    #[default]
    Integrated,
    None,
}

impl CredentialRetrieval {
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Prompt => "Prompt",
            Self::Store => "Store",
            Self::Integrated => "Integrated",
            Self::None => "None",
        }
    }

    pub fn from_wire(name: &str) -> Option<Self> {
        match name {
            "Prompt" => Some(Self::Prompt),
            "Store" => Some(Self::Store),
            "Integrated" => Some(Self::Integrated),
            "None" => Some(Self::None),
            _ => None,
        }
    }
}

/// A connection definition. Deliberately has no password: the server never
/// returns one, and one the user enters travels as a [`crate::secret::Secret`].
/// People do type passwords into connection strings; those are left out of
/// everything that is serialized or printed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataSourceDefinition {
    pub extension: String,
    #[serde(serialize_with = "without_password")]
    pub connect_string: String,
    /// The connection string had a password that is not in `connect_string`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub password_removed: bool,
    /// The connection string in the report itself is used as it is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub use_original_connect_string: bool,
    /// The connection string in the report is an expression.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub original_is_expression: bool,
    pub credentials: CredentialRetrieval,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub windows_credentials: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub impersonate_user: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

fn without_password<S: serde::Serializer>(text: &str, to: S) -> Result<S::Ok, S::Error> {
    to.serialize_str(&crate::rdl::redact_connect_string(text).0)
}

impl std::fmt::Debug for DataSourceDefinition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match serde_json::to_string(self) {
            Ok(text) => f.write_str(&text),
            Err(_) => Err(std::fmt::Error),
        }
    }
}

impl Default for DataSourceDefinition {
    fn default() -> Self {
        Self {
            extension: "SQL".into(),
            connect_string: String::new(),
            password_removed: false,
            use_original_connect_string: false,
            original_is_expression: false,
            credentials: CredentialRetrieval::Integrated,
            windows_credentials: false,
            impersonate_user: false,
            prompt: None,
            user_name: None,
            enabled: true,
        }
    }
}

impl DataSourceDefinition {
    pub fn needs_password(&self) -> bool {
        self.credentials == CredentialRetrieval::Store
    }

    /// Whether the connection string has a password typed into it.
    pub fn has_typed_password(&self) -> bool {
        crate::rdl::redact_connect_string(&self.connect_string).1
    }

    /// For files: without the password, and marked as such.
    pub fn without_password(mut self) -> Self {
        let (text, removed) = crate::rdl::redact_connect_string(&self.connect_string);
        self.connect_string = text;
        self.password_removed |= removed;
        self
    }
}

/// How one data source name inside a report or shared dataset is bound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemDataSource {
    pub name: String,
    pub binding: DataSourceBinding,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum DataSourceBinding {
    Shared {
        path: String,
    },
    Embedded {
        definition: DataSourceDefinition,
    },
    /// It pointed at a shared data source that is gone.
    Broken,
}

/// A shared dataset a report uses, by the name the report gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataSetReference {
    pub name: String,
    /// `None` when the reference is broken.
    pub path: Option<String>,
}

/// Parameter settings as the server holds them, which can differ from the RDL.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParameterSetting {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// False with an empty prompt means internal; false with a prompt, hidden.
    #[serde(default)]
    pub prompt_user: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_blank: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multi_value: bool,
    /// The default comes from a query, so there is no value to carry over.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default_from_query: bool,
    /// `None` inside the list is a null default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults: Option<Vec<Option<String>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    pub account: String,
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemPolicies {
    pub inherited: bool,
    pub policies: Vec<Policy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NameValue {
    pub name: String,
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscription {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// The report it belongs to.
    pub report: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub data_driven: bool,
    /// `Report Server Email`, `Report Server FileShare`, ...
    pub delivery_extension: String,
    /// Delivery settings, without anything that looks like a password.
    pub delivery_settings: Vec<NameValue>,
    pub event_type: String,
    /// Schedule XML, or the id of a shared schedule.
    pub match_data: String,
    /// Name of the shared schedule `match_data` points at, so it can be found
    /// again on another server where the id differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_schedule: Option<String>,
    pub parameters: Vec<NameValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<DateTime<Utc>>,
    /// False when it does not run: somebody turned it off or paused its shared
    /// schedule, or the server gave up on it.
    #[serde(default = "yes")]
    pub active: bool,
}

/// A shared schedule. The definition is kept as the server's own XML so every
/// recurrence it knows survives.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedSchedule {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub name: String,
    /// Children of `ScheduleDefinition`, without namespaces.
    pub definition_xml: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
}

/// Everything beside the definition file. `None` means it was not read.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemSettings {
    /// Resources only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_sources: Vec<ItemDataSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub datasets: Vec<DataSetReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<ParameterSetting>,
    /// The report a linked report points at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policies: Option<ItemPolicies>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriptions: Option<Vec<Subscription>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub product: String,
    pub version: String,
    pub edition: String,
    /// Whether the web portal's REST API answers. Power BI reports, workbooks
    /// and KPIs are only reachable through it.
    pub rest: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest_problem: Option<String>,
}

/// Delivery settings that hold secrets are never kept, whatever the server
/// sends: it returns them encrypted or blank and they mean nothing elsewhere.
pub fn is_secret_setting(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("password") || name == "pwd" || name.contains("secret")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(item_name("/Sales/Daily"), "Daily");
        assert_eq!(parent_path("/Sales/Daily"), "/Sales");
        assert_eq!(parent_path("/Daily"), "/");
        assert_eq!(parent_path("/"), "/");
        assert_eq!(join_path("/", "A"), "/A");
        assert_eq!(join_path("/A", "B"), "/A/B");
        assert!(is_under("/sales/Daily", "/Sales"));
        assert!(is_under("/Sales", "/Sales/"));
        assert!(is_under("/anything", "/"));
        assert!(!is_under("/SalesOld/x", "/Sales"));
    }

    #[test]
    fn kinds_round_trip_and_order_puts_dependencies_first() {
        for kind in ItemKind::ALL {
            assert_eq!(ItemKind::from_soap(kind.wire_name()), kind);
        }
        assert_eq!(ItemKind::from_rest("ReportModel"), ItemKind::ReportModel);
        assert!(ItemKind::Folder < ItemKind::DataSource);
        assert!(ItemKind::DataSource < ItemKind::DataSet);
        assert!(ItemKind::DataSet < ItemKind::Report);
        assert!(ItemKind::Report < ItemKind::LinkedReport);
    }

    #[test]
    fn password_settings_are_recognized() {
        assert!(is_secret_setting("PASSWORD"));
        assert!(!is_secret_setting("USERNAME"));
    }
}
