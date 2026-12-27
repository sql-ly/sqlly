//! What a place with reports can do: a server, or an export folder.

use async_trait::async_trait;
use bytes::Bytes;

use crate::error::Result;
use crate::model::{
    CatalogItem, DataSourceDefinition, ItemDataSource, ItemPolicies, ItemSettings,
    ParameterSetting, ServerInfo, SharedSchedule, Subscription,
};
use crate::secret::Secret;
use crate::text::Text;

/// The optional parts of an item's settings. Reading them costs a request each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Wanted {
    pub security: bool,
    pub subscriptions: bool,
}

/// Whether a list has the items only the web portal knows. When not, their
/// absence says nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalItems {
    Listed,
    /// The server is too old for them.
    NoApi,
    /// Everything else was read, and these were not.
    Unread(Text),
}

impl PortalItems {
    pub fn unread(self) -> Option<Text> {
        match self {
            Self::Unread(why) => Some(why),
            _ => None,
        }
    }
}

#[async_trait]
pub trait Library: Send + Sync {
    /// Host or folder name, for messages.
    fn label(&self) -> String;

    /// Every item the account can see, folders included, root excluded.
    async fn list(&self) -> Result<Vec<CatalogItem>>;

    /// The definition file: RDL, RSD, a resource's bytes, PBIX, XLSX, KPI JSON.
    async fn definition(&self, item: &CatalogItem) -> Result<Bytes>;

    async fn data_source(&self, path: &str) -> Result<DataSourceDefinition>;

    async fn settings(&self, item: &CatalogItem, wanted: Wanted) -> Result<ItemSettings>;

    async fn schedules(&self) -> Result<Vec<SharedSchedule>>;

    /// What the last `list` knew about Power BI reports, workbooks and KPIs.
    async fn portal_items(&self) -> PortalItems {
        PortalItems::Listed
    }
}

/// A login for one data source, entered by the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub user_name: String,
    pub password: Secret,
    pub windows: bool,
}

/// Writes. Each call is one change the plan already described.
#[async_trait]
pub trait ReportServer: Library {
    async fn info(&self) -> Result<ServerInfo>;

    /// One item as `list` would give it, read again from the server.
    async fn list_one(&self, path: &str) -> Result<Option<CatalogItem>>;

    async fn create_folder(&self, item: &CatalogItem) -> Result<()>;

    /// Returns the server's warnings about the definition.
    async fn write_definition(
        &self,
        item: &CatalogItem,
        content: Bytes,
        overwrite: bool,
    ) -> Result<Vec<String>>;

    async fn write_data_source(
        &self,
        item: &CatalogItem,
        definition: &DataSourceDefinition,
        password: Option<&Secret>,
        overwrite: bool,
    ) -> Result<()>;

    async fn write_link(&self, item: &CatalogItem, target: &str, exists: bool) -> Result<()>;

    /// `logins` holds the entered login per data source name.
    async fn bind_data_sources(
        &self,
        item: &CatalogItem,
        sources: &[ItemDataSource],
        logins: &[(String, Login)],
    ) -> Result<()>;

    /// `(name in the report, shared dataset path)`.
    async fn bind_datasets(&self, item: &CatalogItem, datasets: &[(String, String)]) -> Result<()>;

    async fn set_parameters(
        &self,
        item: &CatalogItem,
        parameters: &[ParameterSetting],
    ) -> Result<()>;

    async fn set_policies(&self, item: &CatalogItem, policies: &ItemPolicies) -> Result<()>;

    /// Returns the id the server gave it.
    async fn create_schedule(&self, schedule: &SharedSchedule) -> Result<String>;

    /// Returns the id the server gave it. It runs from then on.
    async fn create_subscription(&self, subscription: &Subscription) -> Result<String>;

    /// For one just created. A server that cannot turn it off must not keep it.
    async fn turn_off_or_remove(&self, report: &str, id: &str) -> Result<()>;

    async fn disable_subscription(&self, report: &str, id: &str) -> Result<()>;
}
