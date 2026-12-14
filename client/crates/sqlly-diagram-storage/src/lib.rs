//! `sqlly-diagram-storage` — local diagram persistence for SQLLY Diagram
//! Studio (Spec §12).
//!
//! One [`DiagramRepository`] contract, two implementations:
//!
//! * [`MemoryRepository`] — in-memory, on every target including
//!   `wasm32-unknown-unknown` (tests, the browser smoke harness, scratch
//!   stores).
//! * [`SqliteRepository`] *(feature `sqlite`, native only)* — the four
//!   SQLite tables of Spec §12 (`diagram`, `diagram_event`,
//!   `diagram_command_receipt`, `diagram_local_view`) plus the per-user
//!   `diagram_source_connection` sidecar, migration on open, WAL, a
//!   transaction per accepted batch, head-revision compare, receipt-based
//!   dedupe, snapshot compaction at the policy thresholds (default: every
//!   100 events or 4 MiB of event bytes, whichever first) with
//!   same-transaction pruning, replay validation on open, and a rolling
//!   backup ring (default 5) cut before open-repair and compaction.
//!
//! # Storage boundaries
//!
//! * **No credentials, ever.** The store holds diagram data, events,
//!   receipts and the local personal view. Which local connection a source
//!   maps to is kept beside the diagram as a
//!   [`SourceConnectionMapping`] — a reference into the keyring-backed
//!   sidecar, never a secret, and never part of the portable document.
//! * **No engine dependency.** CONTRACTS pins this crate to
//!   `model + protocol`; the reducer enters on open through the
//!   [`ReplayValidator`] trait the host wires (see the trait docs), and
//!   post-batch document state arrives in the append requests from the
//!   caller that ran the reducer.
//! * **Protocol encodings only.** Event rows are prost
//!   `wire::CommittedBatch` blobs and receipt results are prost
//!   `wire::CommandResult` blobs; the snapshot is the model's canonical
//!   JSON, the exact bytes the engine's state hash covers;
//!   `request_hash` is SHA-256 over the canonical `wire::CommandBatch`
//!   encoding ([`encoding::request_hash`]). No second serialization exists.
//! * **Deterministic time and identity.** Every timestamp comes from the
//!   injected [`Clock`] and every diagram identity from the caller (a
//!   clone takes the new `DiagramId` it should have); this crate never
//!   reads the system clock or draws randomness.
//!
//! # WASM
//!
//! The default feature set compiles for `wasm32-unknown-unknown` and pulls
//! no native dependencies. The `sqlite` feature must not be enabled on that
//! target (the workspace rusqlite bundles SQLite's C sources); the browser
//! build persists through its own IndexedDB adapter implementing the same
//! trait. [`atomic_write_file`] is native-only for the same reason: it is
//! a filesystem operation.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[cfg(not(target_arch = "wasm32"))]
pub mod atomic_io;
pub mod clock;
pub mod encoding;
pub mod error;
mod memory;
pub mod policy;
pub mod records;
mod replay;
pub mod traits;

#[cfg(feature = "sqlite")]
pub mod sqlite;

#[cfg(test)]
mod testing;

#[cfg(not(target_arch = "wasm32"))]
pub use crate::atomic_io::atomic_write_file;
#[cfg(not(target_arch = "wasm32"))]
pub use crate::clock::SystemClock;
pub use crate::clock::{Clock, FixedClock};
pub use crate::error::{Result, StorageError};
pub use crate::memory::MemoryRepository;
pub use crate::policy::{BackupPolicy, SnapshotPolicy};
pub use crate::records::{
    AcceptedEvent, AppendBatch, AppendOutcome, BackupInfo, DiagramRecord, DiagramSummary,
    OpenedDiagram, ReceiptKey, ReceiptRecord, ReceiveBatch, ReceiveOutcome, Repair, SnapshotRecord,
    SnapshotState, SnapshotTaken, SourceConnectionMapping,
};
pub use crate::replay::{ReplayValidator, Structural};
pub use crate::traits::DiagramRepository;

#[cfg(feature = "sqlite")]
pub use crate::sqlite::SqliteRepository;
