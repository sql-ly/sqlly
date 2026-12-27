//! SQL Server Reporting Services (native mode) and Power BI Report Server.
//!
//! * [`model`], [`xml`], [`rdl`]: catalog items and report definitions. RDL is
//!   untrusted input: no DTDs or entities, bounded size, depth and node count.
//! * [`sqlrefs`], [`impact`]: which tables, columns and routines a report's
//!   SQL uses, from SQLly's SQL parser, and who uses a given one.
//! * [`paths`], [`folder`]: the export folder (plain files plus a manifest).
//! * [`plan`], [`deploy`]: one engine for copy, import and deployment to many
//!   servers. Nothing is written without a plan made against the live target.
//! * [`record`]: a run in a file, for a retry in another process.
//! * [`compare`], [`usage`], [`readiness`]: drift, execution log, checklist.
//! * [`ntlm`], [`http`], [`soap`], [`rest`], [`server`]: the wire.
//! * [`profiles`]: saved servers; passwords live in the OS credential store.
#![forbid(unsafe_code)]

pub mod compare;
pub mod deploy;
pub mod error;
pub mod folder;
pub mod http;
pub mod impact;
pub mod library;
#[cfg(feature = "mock")]
pub mod mock;
pub mod model;
pub mod ntlm;
pub mod paths;
pub mod place;
pub mod plan;
pub mod profiles;
pub mod rdl;
pub mod readiness;
pub mod record;
pub mod report;
pub mod rest;
pub mod secret;
pub mod server;
pub mod soap;
pub mod sqlrefs;
pub mod state;
pub mod text;
pub mod usage;
pub mod xml;

pub use error::{Result, SsrsError};
pub use model::*;
pub use text::Text;
