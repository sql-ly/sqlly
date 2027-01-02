//! Every database backend SQLLY talks to, behind one set of traits.
//!
//! `driver` holds the traits and shared connection plumbing; `tds`, `pg`,
//! `mysql`, `sqlite`, `libsql`, `duckdb`, `clickhouse`, `oracle`, `redis`,
//! `kusto`, `snowflake`, `bigquery`, `databricks` and `redshift` implement them per engine; `ssh` is the tunnelling (SSH, SOCKS, HTTP
//! proxy) the network backends dial through.
//!
//! Native-only. The browser build swaps in `sqlly-services`' own wasm
//! executors instead of depending on this crate at all.

pub mod bigquery;
pub mod clickhouse;
pub mod connect_hint;
pub mod databricks;
pub mod driver;
pub mod duckdb;
pub mod fault;
pub mod kusto;
#[cfg(not(target_arch = "wasm32"))]
pub mod lance;
pub mod libsql;
pub mod mysql;
pub mod oracle;
pub mod pg;
pub mod redis;
pub mod redshift;
pub mod snowflake;
pub(crate) mod sql_text;
/// Whether running `sql` may switch the session to another database, so the
/// engine confirms it with `DB_NAME()` afterwards.
pub use sql_text::may_change_database;
pub mod sqlite;
pub mod ssas;
pub mod ssh;
pub mod tcp_dial;
pub mod tcp_keepalive;
pub mod tds;
#[cfg(test)]
pub(crate) mod test_secret;
