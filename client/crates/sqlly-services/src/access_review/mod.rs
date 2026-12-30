//! Database access reviews: collect who can access what across servers and databases, compare it
//! with an earlier review, record decisions, and produce evidence and a revoke script.
//!
//! The reviewable unit is a direct assignment ([`AccessItem`]) because that is what can be
//! revoked; effective access is derived from it. Anything that could not be read is carried as a
//! warning or a scope status, never as an empty result. Nothing here changes a server.

mod allow;
pub mod collect;
pub mod compare;
pub mod decisions;
pub mod directory;
pub mod evidence;
pub mod gaps;
pub mod items;
pub mod merge;
pub mod model;
pub mod notice;
pub mod record;
pub mod restrictions;
mod revoke;
mod same_way;
mod sheet_text;
#[cfg(not(target_arch = "wasm32"))]
pub mod store;
#[cfg(test)]
mod tests;

pub use collect::{
    CollectError, CollectOptions, CollectTarget, DatabaseChoice, Progress, collect, server_address,
    supports_engine,
};
pub use compare::{
    Change, ChangeKind, Comparison, ExpectedChange, compare_reviews, parse_expected_changes,
};
pub use decisions::{
    DecisionError, NoteQuestion, SheetError, SheetImport, apply_decision_sheet, current_decisions,
    decision_sheet_csv, record_decision, verify_decision_log,
};
pub use directory::{ImportedGroups, parse_group_file};
pub use evidence::{
    EvidenceFile, EvidencePack, MANIFEST_NAME, build_evidence_pack, changes_csv,
    left_by_the_system, unlisted_files, verify_manifest,
};
pub use gaps::{
    AcceptError, Acceptance, Gap, GapKind, ServerChange, accept_gaps, accept_other_servers,
    open_unread_groups, similar_groups, verify_acceptances,
};
pub use merge::{Kept, Saved, combine, merge};
pub use model::*;
pub use notice::{Notice, english};
pub use revoke::{RevokeScript, build_revoke_script};
#[cfg(not(target_arch = "wasm32"))]
pub use store::{ReviewStore, ReviewStoreError, ReviewSummary, library_folder};
