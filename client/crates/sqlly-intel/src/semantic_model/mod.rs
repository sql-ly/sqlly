//! What a semantic model contains, however it was read.
//!
//! Power BI and Analysis Services describe a model in several documented
//! ways, and how much an account may read decides which one answers:
//!
//! 1. the tabular metadata rowsets (`TMSCHEMA_*` / `INFO.*()`), for accounts
//!    that may see the model's definition;
//! 2. `INFO.VIEW.*()`, which any reader of a Power BI model may call;
//! 3. the OLAP schema rowsets (`MDSCHEMA_*`), for readers of an Analysis
//!    Services database and for multidimensional cubes;
//! 4. `COLUMNSTATISTICS()`, which only knows tables and columns.
//!
//! [`build`] turns any of them into one [`ModelCatalog`]; [`answer`] turns a
//! catalog into the rows the explorer, IntelliSense and the Model Explorer
//! ask for. Both are pure: the driver does the talking.

pub mod answer;
pub mod build;

pub use answer::{CatalogRequest, ModelSection, model_request, model_sql};

/// The one schema a model's tables are filed under, since a model has none.
pub const MODEL_SCHEMA: &str = "Model";

/// How the catalog was read, richest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CatalogSource {
    /// Tabular metadata: everything.
    #[default]
    Metadata,
    /// `INFO.VIEW.*()`: no hierarchies, partitions or roles.
    Views,
    /// `MDSCHEMA_*`: measures and hierarchies, no relationships.
    Olap,
    /// `COLUMNSTATISTICS()`: table and column names only.
    Statistics,
}

/// A semantic model's definition.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelCatalog {
    pub source: CatalogSource,
    pub tables: Vec<ModelTable>,
    pub columns: Vec<ModelColumn>,
    pub measures: Vec<ModelMeasure>,
    pub relationships: Vec<ModelRelationship>,
    pub hierarchies: Vec<ModelHierarchy>,
    pub partitions: Vec<ModelPartition>,
    pub roles: Vec<ModelRole>,
    /// Parts that could not be read, as sentences for the user.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelTable {
    pub name: String,
    pub description: String,
    pub hidden: bool,
    /// The DAX of a calculated table.
    pub expression: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelColumn {
    pub table: String,
    pub name: String,
    /// `string`, `int64`, `double`, `dateTime`, `decimal`, `boolean`,
    /// `binary`, `variant`, or empty when unknown.
    pub data_type: String,
    pub description: String,
    pub hidden: bool,
    pub key: bool,
    pub nullable: bool,
    pub calculated: bool,
    pub expression: String,
    pub format: String,
    pub folder: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelMeasure {
    pub table: String,
    pub name: String,
    pub data_type: String,
    /// The formula; empty when the account may not read it.
    pub expression: String,
    pub description: String,
    pub format: String,
    pub folder: String,
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelRelationship {
    pub name: String,
    pub from_table: String,
    pub from_column: String,
    pub from_many: bool,
    pub to_table: String,
    pub to_column: String,
    pub to_many: bool,
    pub active: bool,
    pub both_directions: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelHierarchy {
    pub table: String,
    pub name: String,
    pub levels: Vec<String>,
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelPartition {
    pub table: String,
    pub name: String,
    pub mode: String,
    pub kind: String,
    pub state: String,
    pub refreshed: String,
    /// The query, M or DAX that fills it.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelRole {
    pub name: String,
    pub permission: String,
    pub description: String,
}

/// Memory one column uses.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ColumnStorage {
    pub table: String,
    pub column: String,
    pub data_type: String,
    pub encoding: String,
    pub cardinality: Option<u64>,
    pub rows: u64,
    pub data_bytes: u64,
    pub dictionary_bytes: u64,
    pub hierarchy_bytes: u64,
}

impl ColumnStorage {
    pub fn total_bytes(&self) -> u64 {
        self.data_bytes + self.dictionary_bytes + self.hierarchy_bytes
    }
}
