//! Vector databases: Qdrant and Pinecone.

pub mod pinecone;
pub mod qdrant;

use serde_json::Value;

/// What a nearest-neighbour search starts from.
#[derive(Clone, Debug, PartialEq)]
pub enum SearchBy {
    Vector(Vec<f32>),
    /// The id of a stored record, whose own vector is used.
    Record(String),
}

/// A search a form can fill in. Each store turns it into its own statement
/// with `search_statement`, which the user can then edit.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorSearch {
    /// The collection, or the index.
    pub container: String,
    /// Pinecone only.
    pub namespace: Option<String>,
    pub by: SearchBy,
    /// A filter in the store's own JSON.
    pub filter: Option<Value>,
    pub limit: usize,
}

/// A vector with the digits a person would write: 0.1, not
/// 0.10000000149011612.
fn vector_json(vector: &[f32]) -> Value {
    vector
        .iter()
        .map(|number| serde_json::from_str::<Value>(&number.to_string()).unwrap_or_default())
        .collect()
}
