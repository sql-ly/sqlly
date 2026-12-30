#![forbid(unsafe_code)]

//! SQL Server (TDS) driver built on `tiberius`.
//!
//! Module map:
//! - [`transport`] — the [`SqlServerTransport`] contract, the concrete
//!   [`TiberiusTransport`], and the event-publishing [`ConnectionService`].
//! - [`client`] — opening a warm [`TdsClient`] from a profile (config, auth,
//!   Azure gateway login routing).
//! - [`cancel`] — server-side cancellation.
//! - [`execute`] — the streaming execution engine ([`execute_on_client`]) plus
//!   the parameterized helpers ([`query_rows_on_client`], …).
//! - [`convert`] — tiberius column/type → [`sqlly_core::CellValue`] mapping.
//! - [`sql_text`] — cheap SQL-text classification gates (`USE`, transactions).
//! - [`error`] — error types and tiberius error mapping/formatting.
//! - [`catalog`] — schema/catalog queries for the explorer tree.

mod cancel;
pub mod catalog;
mod client;
mod convert;
pub mod error;
mod execute;
pub mod graph;
#[cfg(test)]
mod open_transaction_tests;
pub mod result_set;
#[cfg(any(test, feature = "test-server"))]
pub mod test_server;
pub mod transport;

pub use cancel::{TdsCancelHandle, TdsKill};
pub use client::{TdsClient, azure_sql_login, cancel_handle, open_client};
pub use execute::{
    ExecuteOutcome, execute_batch_on_client, execute_batch_or_fault, execute_on_client,
    execute_on_client_in_transaction, execute_on_client_keep_transaction, execute_params_on_client,
    planned_batches, policied_batch, query_rows_on_client, query_rows_or_fault,
    says_changes_not_kept,
};
pub use transport::{ConnectionService, SqlServerTransport, TiberiusTransport};

// `SqlParam` and `MaterializedResultSet` moved to `sqlly-core` so the pure SQL
// builders in `sqlly-services::row_editing` compile on wasm; the re-export
// keeps every existing `crate::tds::SqlParam` path working.
pub use sqlly_core::{MaterializedResultSet, SqlParam};

// Crate-internal shorthands so sibling modules (e.g. `catalog`) can keep using
// `crate::tds::connect` / `crate::tds::column_data_to_cell` paths.
pub(crate) use client::connect;
pub(crate) use convert::column_data_to_cell;
