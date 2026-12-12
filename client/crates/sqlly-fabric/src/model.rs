//! Shared Fabric resource model. Identity is always the stable GUID pair
//! (workspace id, item id); display names are labels, never keys.

use serde::{Deserialize, Serialize};

/// Fabric item types SQLLY knows by name. Anything else is kept verbatim in
/// `Other` so an unknown type is listed, never dropped.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ItemType {
    Lakehouse,
    Warehouse,
    SqlEndpoint,
    SqlDatabase,
    MirroredDatabase,
    Eventhouse,
    KqlDatabase,
    KqlQueryset,
    KqlDashboard,
    Eventstream,
    DataPipeline,
    CopyJob,
    Dataflow,
    Notebook,
    SparkJobDefinition,
    Environment,
    SemanticModel,
    Report,
    GraphQlApi,
    Other(String),
}

impl ItemType {
    /// Parses the REST `type` string (`"Lakehouse"`, `"SQLEndpoint"`, …).
    pub fn from_api(raw: &str) -> Self {
        match raw {
            "Lakehouse" => Self::Lakehouse,
            "Warehouse" => Self::Warehouse,
            "SQLEndpoint" => Self::SqlEndpoint,
            "SQLDatabase" => Self::SqlDatabase,
            "MirroredDatabase" => Self::MirroredDatabase,
            "Eventhouse" => Self::Eventhouse,
            "KQLDatabase" => Self::KqlDatabase,
            "KQLQueryset" => Self::KqlQueryset,
            "KQLDashboard" => Self::KqlDashboard,
            "Eventstream" => Self::Eventstream,
            "DataPipeline" => Self::DataPipeline,
            "CopyJob" => Self::CopyJob,
            "Dataflow" => Self::Dataflow,
            "Notebook" => Self::Notebook,
            "SparkJobDefinition" => Self::SparkJobDefinition,
            "Environment" => Self::Environment,
            "SemanticModel" => Self::SemanticModel,
            "Report" => Self::Report,
            "GraphQLApi" => Self::GraphQlApi,
            other => Self::Other(other.to_string()),
        }
    }

    /// The REST `type` string; round-trips [`ItemType::from_api`].
    pub fn api_name(&self) -> &str {
        match self {
            Self::Lakehouse => "Lakehouse",
            Self::Warehouse => "Warehouse",
            Self::SqlEndpoint => "SQLEndpoint",
            Self::SqlDatabase => "SQLDatabase",
            Self::MirroredDatabase => "MirroredDatabase",
            Self::Eventhouse => "Eventhouse",
            Self::KqlDatabase => "KQLDatabase",
            Self::KqlQueryset => "KQLQueryset",
            Self::KqlDashboard => "KQLDashboard",
            Self::Eventstream => "Eventstream",
            Self::DataPipeline => "DataPipeline",
            Self::CopyJob => "CopyJob",
            Self::Dataflow => "Dataflow",
            Self::Notebook => "Notebook",
            Self::SparkJobDefinition => "SparkJobDefinition",
            Self::Environment => "Environment",
            Self::SemanticModel => "SemanticModel",
            Self::Report => "Report",
            Self::GraphQlApi => "GraphQLApi",
            Self::Other(raw) => raw,
        }
    }

    /// Whether SQLLY can open this item's TDS endpoint in a SQL tab.
    pub fn has_sql_endpoint(&self) -> bool {
        matches!(
            self,
            Self::Warehouse | Self::SqlEndpoint | Self::SqlDatabase | Self::MirroredDatabase
        )
    }
}

/// Stable identity of a Fabric resource (spec §13 `ResourceKey`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResourceKey {
    pub workspace_id: String,
    pub item_id: String,
}

/// Environment label on a workspace. `source` says whether the user set it
/// or SQLLY guessed it from the workspace name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Environment {
    Dev,
    Test,
    Prod,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LabelSource {
    User,
    WorkspaceName,
    /// The workspace is assigned to a deployment pipeline stage; overrides
    /// the name guess.
    DeploymentStage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EnvironmentLabel {
    pub environment: Environment,
    pub source: LabelSource,
}

/// Guesses an environment from a workspace name: a trailing or bracketed
/// `Dev`/`Development`, `Test`/`QA`/`UAT`, `Prod`/`Production` token.
/// Returns `None` when no token is present; never guesses from substrings
/// inside words ("Product" is not "Prod").
pub fn environment_from_name(name: &str) -> Option<EnvironmentLabel> {
    let env = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .find_map(|token| match token.to_ascii_lowercase().as_str() {
            "dev" | "development" => Some(Environment::Dev),
            "test" | "qa" | "uat" | "staging" => Some(Environment::Test),
            "prod" | "production" | "prd" => Some(Environment::Prod),
            _ => None,
        })?;
    Some(EnvironmentLabel {
        environment: env,
        source: LabelSource::WorkspaceName,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub display_name: String,
    pub description: Option<String>,
    pub capacity_id: Option<String>,
    pub environment: Option<EnvironmentLabel>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub key: ResourceKey,
    pub item_type: ItemType,
    pub display_name: String,
    pub description: Option<String>,
    pub folder_id: Option<String>,
}

/// Where a fact came from (spec: "label source and timestamp").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FactSource {
    FabricRest,
    SqlEndpoint,
    DeltaLog,
    OneLake,
    SampleData,
}

/// Per-operation support for an item type (spec §3 capability flags).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Support {
    Supported,
    NotSupported,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Operation {
    ReadDefinition,
    ListJobs,
    SqlQuery,
    OneLakeFiles,
    KqlQuery,
}

impl Operation {
    pub const ALL: [Operation; 5] = [
        Operation::ReadDefinition,
        Operation::ListJobs,
        Operation::SqlQuery,
        Operation::OneLakeFiles,
        Operation::KqlQuery,
    ];
}

/// Documented support for `op` on `item_type`, from the public item
/// management support matrix. `Unknown` for types not in the matrix; a live
/// probe may still refine it.
pub fn documented_support(item_type: &ItemType, op: Operation) -> Support {
    use ItemType as T;
    use Support::*;
    match op {
        Operation::ReadDefinition => match item_type {
            T::Notebook
            | T::DataPipeline
            | T::SemanticModel
            | T::Report
            | T::SparkJobDefinition
            | T::KqlDatabase
            | T::KqlQueryset
            | T::KqlDashboard
            | T::Eventhouse
            | T::Eventstream
            | T::MirroredDatabase
            | T::CopyJob
            | T::Dataflow
            | T::Environment
            | T::GraphQlApi
            | T::Lakehouse => Supported,
            T::Warehouse | T::SqlEndpoint | T::SqlDatabase => NotSupported,
            T::Other(_) => Unknown,
        },
        Operation::ListJobs => match item_type {
            T::Notebook
            | T::DataPipeline
            | T::SparkJobDefinition
            | T::CopyJob
            | T::Dataflow
            | T::Lakehouse => Supported,
            T::Other(_) => Unknown,
            _ => NotSupported,
        },
        Operation::SqlQuery => {
            if item_type.has_sql_endpoint() || matches!(item_type, T::Lakehouse) {
                Supported
            } else if matches!(item_type, T::Other(_)) {
                Unknown
            } else {
                NotSupported
            }
        }
        Operation::OneLakeFiles => match item_type {
            T::Lakehouse | T::Warehouse | T::MirroredDatabase | T::KqlDatabase => Supported,
            T::Other(_) => Unknown,
            _ => NotSupported,
        },
        Operation::KqlQuery => match item_type {
            T::KqlDatabase | T::Eventhouse => Supported,
            T::Other(_) => Unknown,
            _ => NotSupported,
        },
    }
}

/// Fabric portal link for a workspace. Item-level portal routes are not
/// documented for every type, so SQLLY links the workspace only.
pub fn portal_workspace_url(workspace_id: &str) -> String {
    format!(
        "https://app.fabric.microsoft.com/groups/{}",
        crate::rest::encode_path_segment(workspace_id)
    )
}

/// A workspace whose item listing failed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedWorkspace {
    pub id: String,
    /// Display name from the workspace listing.
    pub name: String,
    /// The service error, verbatim.
    pub reason: String,
    /// What kind of failure it was, for a plain sentence in the UI.
    #[serde(default)]
    pub kind: ListingFailure,
    /// Short service code (`HTTP 403`, or the Fabric errorCode when sent).
    #[serde(default)]
    pub code: Option<String>,
    /// The service's request ID, for support tickets.
    #[serde(default)]
    pub request_id: Option<String>,
}

/// Why a workspace's item listing failed, coarse enough to explain in one
/// sentence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ListingFailure {
    /// 403: the identity is not a member, or its role cannot list items.
    NoAccess,
    /// 401: the token expired or was rejected mid-listing.
    SignInExpired,
    /// 404: the workspace was deleted or moved after it was listed.
    NotFound,
    /// 429/430: Fabric throttled the listing.
    Throttled,
    /// Anything else (server error, network, bad response).
    #[default]
    Other,
}

/// A listing that may have stopped early. `complete == false` must be shown
/// as partial; it is never presented as the whole tenant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub workspaces: Vec<Workspace>,
    pub items: Vec<Item>,
    /// Workspaces whose item listing failed, with the reason shown to the user.
    pub failed_workspaces: Vec<FailedWorkspace>,
    /// False when pagination was cut off by the page budget.
    pub complete: bool,
    pub source: FactSource,
    pub observed_at: chrono::DateTime<chrono::Utc>,
}

impl Inventory {
    pub fn items_in<'a>(&'a self, workspace_id: &'a str) -> impl Iterator<Item = &'a Item> + 'a {
        self.items
            .iter()
            .filter(move |i| i.key.workspace_id == workspace_id)
    }

    pub fn item(&self, key: &ResourceKey) -> Option<&Item> {
        self.items.iter().find(|i| &i.key == key)
    }

    pub fn workspace(&self, id: &str) -> Option<&Workspace> {
        self.workspaces.iter().find(|w| w.id == id)
    }

    /// An index for looking up many items by key; see [`ItemIndex`].
    pub fn item_index(&self) -> ItemIndex {
        ItemIndex::new(&self.items)
    }
}

/// Item positions by key, for callers that look up an item per row:
/// [`Inventory::item`] walks the whole list every time. It holds no
/// borrow, so it can be kept next to the inventory it was built from and
/// rebuilt when that changes; a lookup against a list that changed since
/// still answers correctly, by falling back to the walk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemIndex {
    positions: std::collections::HashMap<ResourceKey, usize>,
}

impl ItemIndex {
    /// Indexes `items`; the first item wins when a key repeats.
    pub fn new(items: &[Item]) -> Self {
        let mut positions = std::collections::HashMap::with_capacity(items.len());
        for (at, item) in items.iter().enumerate() {
            positions.entry(item.key.clone()).or_insert(at);
        }
        Self { positions }
    }

    /// The item with `key` in `items`, the list this was built from.
    pub fn item<'a>(&self, items: &'a [Item], key: &ResourceKey) -> Option<&'a Item> {
        match self.positions.get(key).and_then(|&at| items.get(at)) {
            Some(item) if &item.key == key => Some(item),
            // Built from another list, or the list changed since.
            _ => items.iter().find(|i| &i.key == key),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_type_round_trips_and_keeps_unknown() {
        for raw in [
            "Lakehouse",
            "SQLEndpoint",
            "KQLDatabase",
            "GraphQLApi",
            "Reflex",
        ] {
            assert_eq!(ItemType::from_api(raw).api_name(), raw);
        }
        assert_eq!(
            ItemType::from_api("Reflex"),
            ItemType::Other("Reflex".into())
        );
    }

    #[test]
    fn environment_guess_needs_a_whole_token() {
        assert_eq!(
            environment_from_name("Sales [Prod]").map(|l| l.environment),
            Some(Environment::Prod)
        );
        assert_eq!(
            environment_from_name("sales-dev").map(|l| l.environment),
            Some(Environment::Dev)
        );
        assert_eq!(environment_from_name("Product analytics"), None);
        assert_eq!(environment_from_name("Devices"), None);
    }

    #[test]
    fn item_index_finds_what_the_walk_finds() {
        let item = |ws: &str, id: &str, name: &str| Item {
            key: ResourceKey {
                workspace_id: ws.into(),
                item_id: id.into(),
            },
            item_type: ItemType::Notebook,
            display_name: name.into(),
            description: None,
            folder_id: None,
        };
        let mut inv = Inventory {
            workspaces: Vec::new(),
            items: vec![
                item("w1", "a", "A"),
                item("w1", "b", "B"),
                item("w2", "a", "A in w2"),
                item("w1", "b", "B again"),
            ],
            failed_workspaces: Vec::new(),
            complete: true,
            source: FactSource::SampleData,
            observed_at: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        };
        let index = inv.item_index();
        let key = |ws: &str, id: &str| ResourceKey {
            workspace_id: ws.into(),
            item_id: id.into(),
        };
        for k in [
            key("w1", "a"),
            key("w1", "b"),
            key("w2", "a"),
            key("w3", "a"),
        ] {
            assert_eq!(index.item(&inv.items, &k), inv.item(&k), "{k:?}");
        }
        // The first of a repeated key, as the walk gives.
        assert_eq!(
            index
                .item(&inv.items, &key("w1", "b"))
                .unwrap()
                .display_name,
            "B"
        );
        // The list changed after the index was built: still the right item.
        inv.items.remove(0);
        inv.items.push(item("w9", "new", "New"));
        for k in [
            key("w1", "a"),
            key("w1", "b"),
            key("w2", "a"),
            key("w9", "new"),
        ] {
            assert_eq!(index.item(&inv.items, &k), inv.item(&k), "{k:?}");
        }
    }

    #[test]
    fn support_matrix_is_honest_about_unknown_types() {
        let other = ItemType::Other("Reflex".into());
        for op in Operation::ALL {
            assert_eq!(documented_support(&other, op), Support::Unknown);
        }
        assert_eq!(
            documented_support(&ItemType::Warehouse, Operation::ReadDefinition),
            Support::NotSupported
        );
        assert_eq!(
            documented_support(&ItemType::Warehouse, Operation::SqlQuery),
            Support::Supported
        );
    }
}
