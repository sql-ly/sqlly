//! Pure state for the Time Machine's tags, branches, read-only checkouts and
//! safe experiments. Nothing here talks to the dataset; the view asks this
//! model whether an action may start and what to send.

use std::path::{Path, PathBuf};

use sqlly_lance::history::{BranchMergeSupport, DatasetRefs, MAIN_BRANCH};
use sqlly_lance::{RefSelector, TagInfo};

use super::super::management_model::{PreviewGate, WritePermission};
use super::super::model::{LanceCheckout, LanceRefLabel};

/// Lance's limit on tag and branch name length, in bytes.
const MAX_REF_NAME_BYTES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    Tag,
    Branch,
}

/// Why a tag, branch, checkout or copy action cannot start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefsGate {
    Permission(PreviewGate),
    RefsNotLoaded,
    NameRequired,
    /// Leading or trailing spaces, a backslash or NUL, or too long.
    NameInvalid,
    MainBranchReserved,
    NameTaken(RefKind),
    VersionRequired,
    UnknownRef(RefKind),
    ConfirmationMismatch,
    DeleteNotRequested,
    CopyDestinationRelative,
}

/// A delete the user asked for; it runs only once the name is typed back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDelete {
    pub kind: RefKind,
    pub name: String,
    /// The version a tag pointed at when listed; the delete is refused if
    /// the tag has moved since.
    pub expected_version: Option<u64>,
}

/// What a finished checkout should do in the UI. Both open a read-only
/// table tab, the same way the explorer opens versions, tags and branches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutRoute {
    /// A main-branch version: open the pinned historical tab.
    OpenTab(u64),
    /// A tag or branch: open the checkout tab with it in the breadcrumb.
    OpenCheckout(LanceCheckout),
}

impl CheckoutRoute {
    /// `reference` is what was asked for; `branch` and `version` are where
    /// the checkout landed.
    pub fn for_checkout(reference: &RefSelector, branch: Option<&str>, version: u64) -> Self {
        let branch = branch.filter(|branch| *branch != MAIN_BRANCH);
        match (reference, branch) {
            (RefSelector::Tag(name), branch) => Self::OpenCheckout(LanceCheckout::tag(
                name.clone(),
                branch.map(str::to_owned),
                version,
            )),
            (_, None) => Self::OpenTab(version),
            (RefSelector::Branch(name), Some(_)) => {
                Self::OpenCheckout(LanceCheckout::branch(name.clone()))
            }
            (_, Some(branch)) => Self::OpenCheckout(LanceCheckout {
                label: LanceRefLabel::Branch(branch.to_owned()),
                branch: Some(branch.to_owned()),
                version: Some(version),
            }),
        }
    }
}

/// A short success line after a ref change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefsNotice {
    TagCreated { name: String, version: u64 },
    TagDeleted(String),
    BranchCreated { name: String, version: u64 },
    BranchDeleted(String),
}

impl RefsNotice {
    /// The name field a finished change used, which is cleared afterwards;
    /// the other field keeps what was typed.
    pub fn used_input(&self) -> Option<RefKind> {
        match self {
            Self::TagCreated { .. } => Some(RefKind::Tag),
            Self::BranchCreated { .. } => Some(RefKind::Branch),
            Self::TagDeleted(_) | Self::BranchDeleted(_) => None,
        }
    }
}

/// Tag, branch and copy changes need only a connection that allows writes.
/// They never move or rewrite main, so the panel's restore opt-in does not
/// apply to them.
pub fn ref_write_gate(permission: WritePermission) -> Result<(), PreviewGate> {
    if !permission.profile_write_opt_in {
        Err(PreviewGate::ProfileReadOnly)
    } else if permission.runtime_read_only {
        Err(PreviewGate::RuntimeReadOnly)
    } else if let Some(version) = permission.historical_checkout {
        Err(PreviewGate::HistoricalCheckout(version))
    } else {
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct RefsModel {
    refs: Option<DatasetRefs>,
    pending_delete: Option<PendingDelete>,
    delete_confirmation: String,
}

impl RefsModel {
    pub fn refs(&self) -> Option<&DatasetRefs> {
        self.refs.as_ref()
    }

    pub fn set_refs(&mut self, refs: DatasetRefs) {
        // A pending delete of a ref that no longer exists (or a tag that
        // moved) must be asked for again.
        if let Some(pending) = &self.pending_delete
            && !ref_matches(&refs, pending)
        {
            self.cancel_delete();
        }
        self.refs = Some(refs);
    }

    pub fn clear(&mut self) {
        self.refs = None;
        self.cancel_delete();
    }

    /// The backend's reason when branch merge is unavailable.
    pub fn merge_unavailable_reason(&self) -> Option<&str> {
        self.refs.as_ref().map(|refs| match &refs.branch_merge {
            BranchMergeSupport::Unsupported { reason } => reason.as_str(),
        })
    }

    pub fn tag(&self, name: &str) -> Option<&TagInfo> {
        self.refs.as_ref()?.tags.iter().find(|tag| tag.name == name)
    }

    fn exists(&self, kind: RefKind, name: &str) -> bool {
        let Some(refs) = &self.refs else {
            return false;
        };
        match kind {
            RefKind::Tag => refs.tags.iter().any(|tag| tag.name == name),
            RefKind::Branch => {
                name == MAIN_BRANCH || refs.branches.iter().any(|branch| branch.name == name)
            }
        }
    }

    /// Validates a new tag on a main-branch version.
    pub fn new_tag(
        &self,
        permission: Result<(), PreviewGate>,
        name: &str,
        version: Option<u64>,
    ) -> Result<(String, RefSelector), RefsGate> {
        permission.map_err(RefsGate::Permission)?;
        let name = self.new_name(RefKind::Tag, name)?;
        let version = version.ok_or(RefsGate::VersionRequired)?;
        Ok((name, RefSelector::Version(version)))
    }

    /// Validates a new branch from a main-branch version or a listed tag.
    pub fn new_branch(
        &self,
        permission: Result<(), PreviewGate>,
        name: &str,
        from: Option<RefSelector>,
    ) -> Result<(String, RefSelector), RefsGate> {
        permission.map_err(RefsGate::Permission)?;
        let name = self.new_name(RefKind::Branch, name)?;
        let from = from.ok_or(RefsGate::VersionRequired)?;
        if let RefSelector::Tag(tag) = &from
            && !self.exists(RefKind::Tag, tag)
        {
            return Err(RefsGate::UnknownRef(RefKind::Tag));
        }
        Ok((name, from))
    }

    fn new_name(&self, kind: RefKind, name: &str) -> Result<String, RefsGate> {
        if self.refs.is_none() {
            return Err(RefsGate::RefsNotLoaded);
        }
        validate_ref_name(name)?;
        if kind == RefKind::Branch && name == MAIN_BRANCH {
            return Err(RefsGate::MainBranchReserved);
        }
        if self.exists(kind, name) {
            return Err(RefsGate::NameTaken(kind));
        }
        Ok(name.to_owned())
    }

    /// The tag a restore creates at the current head, or `None` when the
    /// reviewer turned it off: `pre-restore-<date>`, then `-2`, `-3`… while
    /// that name is already a tag, so the restore never trips over its own
    /// earlier backup.
    pub fn pre_restore_tag(&self, enabled: bool, date: &str) -> Result<Option<String>, RefsGate> {
        if !enabled {
            return Ok(None);
        }
        let base = format!("pre-restore-{date}");
        let name = (1u32..)
            .map(|n| {
                if n == 1 {
                    base.clone()
                } else {
                    format!("{base}-{n}")
                }
            })
            .find(|name| !self.exists(RefKind::Tag, name))
            .unwrap_or(base);
        self.new_name(RefKind::Tag, &name).map(Some)
    }

    pub fn pending_delete(&self) -> Option<&PendingDelete> {
        self.pending_delete.as_ref()
    }

    pub fn delete_confirmation(&self) -> &str {
        &self.delete_confirmation
    }

    /// Starts a delete that still needs the name typed back.
    pub fn request_delete(
        &mut self,
        permission: Result<(), PreviewGate>,
        kind: RefKind,
        name: &str,
    ) -> Result<(), RefsGate> {
        permission.map_err(RefsGate::Permission)?;
        if kind == RefKind::Branch && name == MAIN_BRANCH {
            return Err(RefsGate::MainBranchReserved);
        }
        if !self.exists(kind, name) {
            return Err(RefsGate::UnknownRef(kind));
        }
        let expected_version = match kind {
            RefKind::Tag => self.tag(name).map(|tag| tag.version),
            RefKind::Branch => None,
        };
        self.pending_delete = Some(PendingDelete {
            kind,
            name: name.to_owned(),
            expected_version,
        });
        self.delete_confirmation.clear();
        Ok(())
    }

    pub fn set_delete_confirmation(&mut self, value: String) {
        self.delete_confirmation = value;
    }

    pub fn cancel_delete(&mut self) {
        self.pending_delete = None;
        self.delete_confirmation.clear();
    }

    /// The delete to run, once the typed name matches exactly.
    pub fn confirm_delete(
        &self,
        permission: Result<(), PreviewGate>,
    ) -> Result<PendingDelete, RefsGate> {
        permission.map_err(RefsGate::Permission)?;
        let pending = self
            .pending_delete
            .clone()
            .ok_or(RefsGate::DeleteNotRequested)?;
        if self.delete_confirmation != pending.name {
            return Err(RefsGate::ConfirmationMismatch);
        }
        Ok(pending)
    }
}

fn ref_matches(refs: &DatasetRefs, pending: &PendingDelete) -> bool {
    match pending.kind {
        RefKind::Tag => refs
            .tags
            .iter()
            .any(|tag| tag.name == pending.name && Some(tag.version) == pending.expected_version),
        RefKind::Branch => refs
            .branches
            .iter()
            .any(|branch| branch.name == pending.name),
    }
}

/// Mirrors the engine's tag and branch name rules so mistakes show before
/// anything is sent.
pub fn validate_ref_name(name: &str) -> Result<(), RefsGate> {
    if name.is_empty() {
        return Err(RefsGate::NameRequired);
    }
    if name.trim().is_empty()
        || name.trim() != name
        || name.len() > MAX_REF_NAME_BYTES
        || name.contains(['\0', '\\'])
    {
        return Err(RefsGate::NameInvalid);
    }
    Ok(())
}

/// Turns the save dialog's answer into the copy's dataset directory: the
/// engine needs an absolute path ending in `.lance`.
pub fn copy_destination(chosen: &Path) -> Result<PathBuf, RefsGate> {
    if !chosen.is_absolute() {
        return Err(RefsGate::CopyDestinationRelative);
    }
    if chosen.extension().and_then(|value| value.to_str()) == Some("lance") {
        return Ok(chosen.to_path_buf());
    }
    let mut name = chosen.file_name().unwrap_or_default().to_os_string();
    name.push(".lance");
    Ok(chosen.with_file_name(name))
}

/// The suggested folder name for a copy of `table` at `version`.
pub fn copy_suggested_name(table: &str, version: u64) -> String {
    format!(
        "{}-v{version}-copy.lance",
        super::super::view_support::sanitize_filename(table)
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sqlly_lance::BranchInfo;
    use sqlly_lance::history::CurrentRef;

    use super::*;

    #[test]
    fn ref_changes_need_a_writable_connection_not_the_restore_opt_in() {
        let writable = WritePermission {
            profile_write_opt_in: true,
            runtime_read_only: false,
            historical_checkout: None,
        };
        // The restore checkbox lives on ReviewGuard; the ref gate never reads it.
        assert_eq!(ref_write_gate(writable), Ok(()));
        let model = RefsModel::default();
        let mut loaded = RefsModel::default();
        loaded.set_refs(refs());
        assert!(
            loaded
                .new_tag(ref_write_gate(writable), "fresh", Some(2))
                .is_ok()
        );
        assert_eq!(
            model.new_tag(ref_write_gate(writable), "fresh", Some(2)),
            Err(RefsGate::RefsNotLoaded)
        );
        for (permission, gate) in [
            (
                WritePermission {
                    profile_write_opt_in: false,
                    ..writable
                },
                PreviewGate::ProfileReadOnly,
            ),
            (
                WritePermission {
                    runtime_read_only: true,
                    ..writable
                },
                PreviewGate::RuntimeReadOnly,
            ),
            (
                WritePermission {
                    historical_checkout: Some(4),
                    ..writable
                },
                PreviewGate::HistoricalCheckout(4),
            ),
        ] {
            assert_eq!(ref_write_gate(permission), Err(gate));
        }
    }

    #[test]
    fn a_finished_change_clears_only_the_name_field_it_used() {
        let tag = RefsNotice::TagCreated {
            name: "good".into(),
            version: 2,
        };
        let branch = RefsNotice::BranchCreated {
            name: "fix".into(),
            version: 2,
        };
        assert_eq!(tag.used_input(), Some(RefKind::Tag));
        assert_eq!(branch.used_input(), Some(RefKind::Branch));
        assert_eq!(RefsNotice::TagDeleted("good".into()).used_input(), None);
        assert_eq!(RefsNotice::BranchDeleted("fix".into()).used_input(), None);
    }

    fn refs() -> DatasetRefs {
        DatasetRefs {
            table: "items".into(),
            current: CurrentRef {
                branch: None,
                head_version: 5,
                lineage: Vec::new(),
            },
            tags: vec![TagInfo {
                name: "good".into(),
                branch: None,
                version: 3,
                created_at: None,
                updated_at: None,
                metadata: BTreeMap::new(),
            }],
            branches: vec![BranchInfo {
                name: "fix".into(),
                parent_branch: None,
                parent_version: 4,
                created_at: None,
                metadata: BTreeMap::new(),
            }],
            branch_merge: BranchMergeSupport::Unsupported {
                reason: "no merge".into(),
            },
        }
    }

    fn loaded() -> RefsModel {
        let mut model = RefsModel::default();
        model.set_refs(refs());
        model
    }

    #[test]
    fn new_tags_validate_name_version_and_duplicates() {
        let model = loaded();
        assert_eq!(
            model.new_tag(Ok(()), "release", Some(5)),
            Ok(("release".into(), RefSelector::Version(5)))
        );
        assert_eq!(
            model.new_tag(Ok(()), "", Some(5)),
            Err(RefsGate::NameRequired)
        );
        assert_eq!(
            model.new_tag(Ok(()), " padded", Some(5)),
            Err(RefsGate::NameInvalid)
        );
        assert_eq!(
            model.new_tag(Ok(()), "a\\b", Some(5)),
            Err(RefsGate::NameInvalid)
        );
        assert_eq!(
            model.new_tag(Ok(()), &"x".repeat(201), Some(5)),
            Err(RefsGate::NameInvalid)
        );
        assert_eq!(
            model.new_tag(Ok(()), "good", Some(5)),
            Err(RefsGate::NameTaken(RefKind::Tag))
        );
        assert_eq!(
            model.new_tag(Ok(()), "release", None),
            Err(RefsGate::VersionRequired)
        );
        assert_eq!(
            RefsModel::default().new_tag(Ok(()), "release", Some(5)),
            Err(RefsGate::RefsNotLoaded)
        );
    }

    #[test]
    fn new_branches_reserve_main_and_need_a_known_tag() {
        let model = loaded();
        assert_eq!(
            model.new_branch(Ok(()), "main", Some(RefSelector::Version(2))),
            Err(RefsGate::MainBranchReserved)
        );
        assert_eq!(
            model.new_branch(Ok(()), "fix", Some(RefSelector::Version(2))),
            Err(RefsGate::NameTaken(RefKind::Branch))
        );
        assert_eq!(
            model.new_branch(Ok(()), "exp", Some(RefSelector::Tag("missing".into()))),
            Err(RefsGate::UnknownRef(RefKind::Tag))
        );
        assert_eq!(
            model.new_branch(Ok(()), "exp", Some(RefSelector::Tag("good".into()))),
            Ok(("exp".into(), RefSelector::Tag("good".into())))
        );
    }

    #[test]
    fn every_write_is_refused_without_write_permission() {
        let mut model = loaded();
        for gate in [
            PreviewGate::ProfileReadOnly,
            PreviewGate::RuntimeReadOnly,
            PreviewGate::HistoricalCheckout(2),
            PreviewGate::PanelWriteLocked,
        ] {
            let denied = Err(RefsGate::Permission(gate));
            assert_eq!(model.new_tag(Err(gate), "t", Some(1)).map(|_| ()), denied);
            assert_eq!(
                model
                    .new_branch(Err(gate), "b", Some(RefSelector::Version(1)))
                    .map(|_| ()),
                denied
            );
            assert_eq!(
                model.request_delete(Err(gate), RefKind::Tag, "good"),
                denied
            );
            assert_eq!(model.confirm_delete(Err(gate)).map(|_| ()), denied);
        }
        assert!(model.pending_delete().is_none());
    }

    #[test]
    fn deletes_need_the_exact_name_typed_back() {
        let mut model = loaded();
        assert_eq!(
            model.confirm_delete(Ok(())),
            Err(RefsGate::DeleteNotRequested)
        );
        assert_eq!(
            model.request_delete(Ok(()), RefKind::Branch, "main"),
            Err(RefsGate::MainBranchReserved)
        );
        assert_eq!(
            model.request_delete(Ok(()), RefKind::Tag, "nope"),
            Err(RefsGate::UnknownRef(RefKind::Tag))
        );
        model
            .request_delete(Ok(()), RefKind::Tag, "good")
            .expect("tag exists");
        assert_eq!(
            model.confirm_delete(Ok(())),
            Err(RefsGate::ConfirmationMismatch)
        );
        model.set_delete_confirmation("Good".into());
        assert_eq!(
            model.confirm_delete(Ok(())),
            Err(RefsGate::ConfirmationMismatch)
        );
        model.set_delete_confirmation("good".into());
        assert_eq!(
            model.confirm_delete(Ok(())),
            Ok(PendingDelete {
                kind: RefKind::Tag,
                name: "good".into(),
                expected_version: Some(3),
            })
        );
        model.cancel_delete();
        assert!(model.pending_delete().is_none());
        assert_eq!(model.delete_confirmation(), "");
    }

    #[test]
    fn a_reload_drops_a_delete_whose_tag_moved() {
        let mut model = loaded();
        model
            .request_delete(Ok(()), RefKind::Tag, "good")
            .expect("tag exists");
        model.set_refs(refs());
        assert!(model.pending_delete().is_some());
        let mut moved = refs();
        moved.tags[0].version = 4;
        model.set_refs(moved);
        assert!(model.pending_delete().is_none());

        model
            .request_delete(Ok(()), RefKind::Branch, "fix")
            .expect("branch exists");
        let mut gone = refs();
        gone.branches.clear();
        model.set_refs(gone);
        assert!(model.pending_delete().is_none());
    }

    #[test]
    fn checkouts_open_the_same_tabs_as_the_explorer() {
        assert_eq!(
            CheckoutRoute::for_checkout(&RefSelector::Version(3), None, 3),
            CheckoutRoute::OpenTab(3)
        );
        assert_eq!(
            CheckoutRoute::for_checkout(&RefSelector::Branch("main".into()), Some("main"), 4),
            CheckoutRoute::OpenTab(4)
        );
        // A branch opens at its head, like the explorer's branch node.
        assert_eq!(
            CheckoutRoute::for_checkout(&RefSelector::Branch("fix".into()), Some("fix"), 2),
            CheckoutRoute::OpenCheckout(LanceCheckout::branch("fix"))
        );
        assert_eq!(
            CheckoutRoute::for_checkout(&RefSelector::Tag("gold".into()), None, 5),
            CheckoutRoute::OpenCheckout(LanceCheckout::tag("gold", None, 5))
        );
        assert_eq!(
            CheckoutRoute::for_checkout(&RefSelector::Tag("trial".into()), Some("fix"), 2),
            CheckoutRoute::OpenCheckout(LanceCheckout::tag("trial", Some("fix".into()), 2))
        );
        let pinned = CheckoutRoute::for_checkout(
            &RefSelector::BranchVersion {
                branch: "fix".into(),
                version: 1,
            },
            Some("fix"),
            1,
        );
        let CheckoutRoute::OpenCheckout(checkout) = pinned else {
            panic!("a branch version opens a checkout tab");
        };
        assert_eq!(checkout.branch.as_deref(), Some("fix"));
        assert_eq!(checkout.version, Some(1));
        assert!(checkout.is_branch_checkout());
    }

    #[test]
    fn copy_destinations_are_absolute_lance_directories() {
        let root = std::env::temp_dir();
        assert_eq!(
            copy_destination(&root.join("trial.lance")),
            Ok(root.join("trial.lance"))
        );
        assert_eq!(
            copy_destination(&root.join("trial")),
            Ok(root.join("trial.lance"))
        );
        assert_eq!(
            copy_destination(&root.join("trial.csv")),
            Ok(root.join("trial.csv.lance"))
        );
        assert_eq!(
            copy_destination(Path::new("relative.lance")),
            Err(RefsGate::CopyDestinationRelative)
        );
        assert_eq!(copy_suggested_name("my items", 3), "my_items-v3-copy.lance");
    }

    #[test]
    fn pre_restore_tag_is_dated_unique_and_optional() {
        let mut model = loaded();
        assert_eq!(model.pre_restore_tag(false, "2026-12-08"), Ok(None));
        assert_eq!(
            model.pre_restore_tag(true, "2026-12-08"),
            Ok(Some("pre-restore-2026-12-08".into()))
        );
        let mut refs = refs();
        for name in ["pre-restore-2026-12-08", "pre-restore-2026-12-08-2"] {
            let mut tag = refs.tags[0].clone();
            tag.name = name.into();
            refs.tags.push(tag);
        }
        model.set_refs(refs);
        assert_eq!(
            model.pre_restore_tag(true, "2026-12-08"),
            Ok(Some("pre-restore-2026-12-08-3".into()))
        );
        assert_eq!(
            RefsModel::default().pre_restore_tag(true, "2026-12-08"),
            Err(RefsGate::RefsNotLoaded)
        );
    }

    #[test]
    fn merge_is_reported_unavailable_with_the_engine_reason() {
        assert_eq!(loaded().merge_unavailable_reason(), Some("no merge"));
        assert_eq!(RefsModel::default().merge_unavailable_reason(), None);
    }
}
