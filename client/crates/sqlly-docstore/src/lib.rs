//! Clients for stores that are not SQL databases. Native only.
//!
//! [`DocStore`] is what the app and the command line see; each engine
//! implements it in its own module and keeps its own query language.

pub mod cassandra;
pub mod cloud;
pub mod cosmos;
pub mod dynamodb;
pub mod firestore;
pub mod mongo;
pub mod shared;
pub mod vector;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("sign-in failed: {0}")]
    SignIn(String),
    /// Refused here, before anything was sent.
    #[error("not allowed: {0}")]
    NotAllowed(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("throttled: {0}")]
    Throttled(String),
    #[error("cancelled")]
    Cancelled,
    /// The connection broke after the request may have reached the server. A
    /// change may have been made.
    #[error("{0}")]
    Lost(String),
    /// The request was sent and nothing says what became of it: a time limit,
    /// a server that failed half way, an answer that cannot be read. A change
    /// may have been made.
    #[error("{0}")]
    Unclear(String),
    #[error("{0}")]
    Failed(String),
}

/// A database, collection, table or index, as the explorer shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Container {
    pub name: String,
    /// `None` for a top-level container.
    pub parent: Option<String>,
    /// The engine's own word for it: "collection", "table", "index".
    pub kind: String,
}

/// One page of documents. `next` is the engine's own cursor, opaque here.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    pub documents: Vec<Value>,
    pub next: Option<String>,
    /// What the read cost, in the engine's own unit, when it says so.
    pub cost: Option<(f64, String)>,
}

/// Whether a statement only reads. Anything that cannot be judged is a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Read,
    Write,
}

#[async_trait]
pub trait DocStore: Send + Sync {
    /// Databases or namespaces when `parent` is `None`, else what is in it.
    async fn containers(
        &self,
        parent: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Container>, StoreError>;

    /// Judge `statement` in the engine's own language, without sending it.
    fn effect(&self, statement: &str) -> Effect;

    /// Run `statement`. A write fails with [`StoreError::NotAllowed`] unless
    /// `allow_writes`; callers pass the connection's policy, never `true`.
    async fn run(
        &self,
        database: Option<&str>,
        statement: &str,
        page: Option<&str>,
        limit: usize,
        allow_writes: bool,
        cancel: &CancellationToken,
    ) -> Result<Page, StoreError>;

    /// Take over the new sign-in that `profile` carries. Only a store that
    /// signs each call with a token that expires has something to do.
    fn keep_signed_in(&self, _profile: &sqlly_core::ConnectionProfile) {}
}

#[cfg(test)]
mod tests {
    use sqlly_core::DatabaseType;

    use super::*;

    /// The operation and its JSON, whatever the order of the keys.
    fn read(statement: &str) -> (String, serde_json::Value) {
        let at = statement.find('{').unwrap_or(statement.len());
        (
            statement[..at].trim().to_string(),
            serde_json::from_str(&statement[at..]).unwrap_or_default(),
        )
    }

    /// The app writes the first request of a container without this crate,
    /// which the browser build does not have.
    #[test]
    fn the_app_browses_with_the_request_each_store_wants() {
        type Browse = fn(Option<&str>, &str) -> String;
        let stores: [(DatabaseType, Browse, Option<&str>); 6] = [
            (
                DatabaseType::DynamoDb,
                dynamodb::browse_statement,
                Some("orders"),
            ),
            (
                DatabaseType::Cassandra,
                cassandra::browse_statement,
                Some("shop"),
            ),
            (DatabaseType::Firestore, firestore::browse_statement, None),
            (DatabaseType::CosmosDb, cosmos::browse_statement, None),
            (DatabaseType::Qdrant, vector::qdrant::browse_statement, None),
            (
                DatabaseType::Pinecone,
                vector::pinecone::browse_statement,
                Some("docs"),
            ),
        ];
        for (db, browse, parent) in stores {
            for parent in [None, parent] {
                let name = "by \"day\"";
                let app = sqlly_lang::docstore::browse_statement(db, parent, name, false);
                assert_eq!(
                    app.as_deref().map(read),
                    Some(read(&browse(parent, name))),
                    "{db:?}"
                );
            }
        }
    }
}
