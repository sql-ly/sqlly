//! Why a statement failed, without the server's words.
//!
//! Error messages quote data: a failed conversion names the value it could
//! not read, a duplicate key names the key. A caller that must not repeat
//! values from the database takes one of these instead of a
//! [`sqlly_core::StudioError`].

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatementFault {
    /// The server refused: its error number or SQLSTATE.
    Server(String),
    /// The connection failed before an answer.
    Connection,
    /// Anything else the driver reports.
    Other,
}
