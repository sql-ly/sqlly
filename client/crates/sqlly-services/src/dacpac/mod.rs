//! DACPAC and BACPAC management: extract, publish, compare, script and inspect
//! SQL Server data-tier packages, and export or import a database with its rows.
//!
//! The work is done by Microsoft's DacFx, which exists only for .NET, so it
//! runs in a small helper process (`client/apps/dacfx-host`). This module is
//! the app's only door to it: [`host`] finds and drives the process,
//! [`protocol`] is the wire format both sides share, and [`DacpacService`]
//! turns a saved connection plus typed options into one request. See
//! `docs/architecture/adr-026-dacfx-helper-process.md`.

pub mod components;
mod error;
pub mod host;
pub mod profiles;
mod protocol;
mod service;
#[cfg(test)]
mod tests;

pub use error::{DacpacError, DacpacErrorKind};
pub use host::{CancelFlag, DacHost, HostProcess, locate_host};
pub use protocol::{
    BacpacExportResult, BacpacImportResult, ComparisonResult, DeployOptions, Difference,
    DifferenceAction, DifferenceDetail, ExtractResult, MessageSeverity, PackageInfo, PackageKind,
    PackageObject, PlanOperation, PlanResult, PlanRisk, PublishResult, RiskKind, SelectionConflict,
    TableData,
};
pub use service::{
    BacpacExportOptions, BacpacImportOptions, ComparisonTarget, DacpacProgress, DacpacService,
    DatabaseRef, ExtractOptions, PublishRequest, TableRows, TargetMode, validate_database_name,
};
