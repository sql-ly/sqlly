//! Limits of a review that may hide access. Such a review counts as incomplete until a person
//! accepts the limit by name; the acceptance is recorded in the review and shown in its report.

use serde::{Deserialize, Serialize};

use super::compare::Comparison;
use super::model::{
    AccessItem, AccessReview, AccountFlag, AssignmentKind, GroupExpansion, GroupStatus, ScopeState,
    WarningLevel, sha256_hex,
};
use super::notice::Notice;

/// What a limit may hide. People accept a kind, not a single message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GapKind {
    /// The database server listed a group's members and can leave some out.
    UnverifiedGroups,
    /// Groups whose members could not be read, or only in part. Accepted group by group.
    UnreadGroups,
    SystemDatabases,
    AzureServerLevel,
    /// Rights this engine has and SQLly could not read.
    UnlistedRights,
    /// A server answered with another name than in the earlier review. Only a comparison shows it.
    OtherServer,
}

impl GapKind {
    pub const ALL: [Self; 6] = [
        Self::UnverifiedGroups,
        Self::UnreadGroups,
        Self::SystemDatabases,
        Self::AzureServerLevel,
        Self::UnlistedRights,
        Self::OtherServer,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Self::UnverifiedGroups => "unverified-groups",
            Self::UnreadGroups => "unread-groups",
            Self::SystemDatabases => "system-databases",
            Self::AzureServerLevel => "azure-server-level",
            Self::UnlistedRights => "unlisted-rights",
            Self::OtherServer => "other-server",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        Self::ALL
            .into_iter()
            .find(|k| k.code().eq_ignore_ascii_case(raw))
    }

    /// How to close the gap instead of accepting it.
    pub fn way_out(self) -> Notice {
        match self {
            Self::UnverifiedGroups => Notice::WayOutGroups,
            Self::UnreadGroups => Notice::WayOutUnreadGroups,
            Self::SystemDatabases => Notice::WayOutSystemDatabases,
            Self::AzureServerLevel => Notice::WayOutAzure,
            Self::UnlistedRights => Notice::WayOutRights,
            Self::OtherServer => Notice::WayOutOtherServer,
        }
    }
}

/// The names an address answered with in two reviews.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerChange {
    pub server: String,
    pub before: String,
    pub now: String,
}

impl ServerChange {
    pub(super) fn of(notice: &Notice) -> Option<Self> {
        match notice {
            Notice::ServerAnswersDifferently {
                server,
                now,
                before,
            } => Some(Self {
                server: server.clone(),
                before: before.clone(),
                now: now.clone(),
            }),
            _ => None,
        }
    }

    pub(super) fn among(&self, notes: &[Notice]) -> bool {
        notes.iter().any(|n| Self::of(n).as_ref() == Some(self))
    }

    pub fn describe(&self) -> String {
        format!("{}: {} before, now {}", self.server, self.before, self.now)
    }
}

/// One limit that may hide access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    pub kind: GapKind,
    pub server: Option<String>,
    pub database: Option<String>,
    pub group: Option<String>,
    pub change: Option<ServerChange>,
    pub reasons: Vec<Notice>,
}

impl Gap {
    /// Where it is, in one line: server, database and group.
    pub fn place(&self) -> String {
        [&self.server, &self.database, &self.group]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" / ")
    }
}

/// A person's statement that they know about some limits and take the result as it is. Records
/// are chained like decisions are, starting from the hash of what was collected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acceptance {
    pub kinds: Vec<GapKind>,
    /// The unread groups this covers, by `Gap::place`. Any other unread group stays open.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// The servers this covers that answered with another name, with both names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<ServerChange>,
    /// Typed in; SQLly does not check who it is.
    pub accepted_by: String,
    pub reason: String,
    pub accepted_at_utc: String,
    pub previous_hash: String,
    pub hash: String,
}

impl Acceptance {
    fn compute_hash(&self) -> String {
        let fields = serde_json::json!([
            "acceptance",
            self.kinds,
            self.groups,
            self.servers,
            self.accepted_by,
            self.reason,
            self.accepted_at_utc,
            self.previous_hash,
        ]);
        sha256_hex(fields.to_string().as_bytes())
    }
}

impl Acceptance {
    pub(super) fn of_server(&self, change: &ServerChange) -> Notice {
        Notice::ServerChangeAccepted {
            server: change.server.clone(),
            now: change.now.clone(),
            before: change.before.clone(),
            name: self.accepted_by.clone(),
            time: self.accepted_at_utc.clone(),
            because: self.reason.clone(),
        }
    }

    /// `system-databases, unread-groups (db:1433 / CORP\Finance)`.
    pub fn describe(&self) -> String {
        let kinds = self.kinds.iter().map(|k| match k {
            GapKind::UnreadGroups => format!("{} ({})", k.code(), self.groups.join(", ")),
            GapKind::OtherServer => {
                let servers: Vec<String> =
                    self.servers.iter().map(ServerChange::describe).collect();
                format!("{} ({})", k.code(), servers.join(", "))
            }
            _ => k.code().to_string(),
        });
        kinds.collect::<Vec<_>>().join(", ")
    }

    /// In one line: who, when, what and why.
    pub fn line(&self) -> String {
        let mut line = format!(
            "Accepted by {} on {}: {}.",
            self.accepted_by,
            self.accepted_at_utc,
            self.describe()
        );
        if !self.reason.is_empty() {
            line.push_str(&format!(" Reason: {}", self.reason));
        }
        line
    }

    pub fn covers(&self, gap: &Gap) -> bool {
        self.kinds.contains(&gap.kind)
            && match gap.kind {
                GapKind::UnreadGroups => self.groups.contains(&gap.place()),
                GapKind::OtherServer => {
                    (gap.change.as_ref()).is_some_and(|c| self.servers.contains(c))
                }
                _ => true,
            }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptError {
    NoName,
    NoReason,
    NothingOpen,
}

impl std::fmt::Display for AcceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoName => "say who accepts the limits of this review",
            Self::NoReason => "say why another server may stand in for the earlier one",
            Self::NothingOpen => "this review has no such limit left to accept",
        })
    }
}

impl std::error::Error for AcceptError {}

/// Names that differ from this one only in case or spacing, to suggest. They never count as the
/// same: a scheduled run would accept another group the day the one that was meant is gone.
pub fn similar_groups<'a>(name: &str, places: &'a [String]) -> Vec<&'a String> {
    let plain = |s: &str| {
        let parts: Vec<&str> = s.split('/').map(str::trim).collect();
        parts.join("/").to_lowercase()
    };
    places.iter().filter(|p| plain(p) == plain(name)).collect()
}

/// The unread groups nobody has accepted yet, as `Gap::place` writes them.
pub fn open_unread_groups(review: &AccessReview) -> Vec<String> {
    let mut places: Vec<String> = review
        .open_gaps()
        .iter()
        .filter(|g| g.kind == GapKind::UnreadGroups)
        .map(Gap::place)
        .collect();
    places.sort();
    places.dedup();
    places
}

/// Records that someone accepts these kinds of limits. Unread groups are never accepted as a kind:
/// each has to be named in `groups`, exactly as `Gap::place` writes it. Whatever this review does not
/// have, or has accepted already, is left out. Returns the kinds recorded.
pub fn accept_gaps(
    review: &mut AccessReview,
    kinds: &[GapKind],
    groups: &[String],
    accepted_by: &str,
    reason: &str,
    accepted_at_utc: &str,
) -> Result<Vec<GapKind>, AcceptError> {
    let accepted_by = accepted_by.trim();
    if accepted_by.is_empty() {
        return Err(AcceptError::NoName);
    }
    let mut gaps = review.open_gaps();
    gaps.retain(|g| match g.kind {
        GapKind::UnreadGroups => groups.contains(&g.place()),
        kind => kinds.contains(&kind),
    });
    let mut open: Vec<GapKind> = gaps.iter().map(|g| g.kind).collect();
    open.sort();
    open.dedup();
    if open.is_empty() {
        return Err(AcceptError::NothingOpen);
    }
    let groups = gaps
        .iter()
        .filter(|g| g.kind == GapKind::UnreadGroups)
        .map(Gap::place)
        .collect();
    append_acceptance(
        review,
        Acceptance {
            kinds: open.clone(),
            groups,
            servers: Vec::new(),
            accepted_by: accepted_by.to_string(),
            reason: reason.trim().to_string(),
            accepted_at_utc: accepted_at_utc.to_string(),
            previous_hash: String::new(),
            hash: String::new(),
        },
    );
    Ok(open)
}

/// Records that someone takes the servers of this review that answered with another name for the
/// ones of the earlier review. Both names are part of the record, so a third server is not covered.
pub fn accept_other_servers(
    review: &mut AccessReview,
    comparison: &Comparison,
    accepted_by: &str,
    reason: &str,
    accepted_at_utc: &str,
) -> Result<(), AcceptError> {
    let (accepted_by, reason) = (accepted_by.trim(), reason.trim());
    if accepted_by.is_empty() {
        return Err(AcceptError::NoName);
    }
    let servers: Vec<ServerChange> = (comparison.server_gaps().into_iter())
        .filter(|g| review.acceptance_of(g).is_none())
        .filter_map(|g| g.change)
        .collect();
    if servers.is_empty() {
        return Err(AcceptError::NothingOpen);
    }
    if reason.is_empty() {
        return Err(AcceptError::NoReason);
    }
    append_acceptance(
        review,
        Acceptance {
            kinds: vec![GapKind::OtherServer],
            groups: Vec::new(),
            servers,
            accepted_by: accepted_by.to_string(),
            reason: reason.to_string(),
            accepted_at_utc: accepted_at_utc.to_string(),
            previous_hash: String::new(),
            hash: String::new(),
        },
    );
    Ok(())
}

/// Puts the record at the end and ties it to the one before.
pub(super) fn append_acceptance(review: &mut AccessReview, mut record: Acceptance) {
    record.previous_hash = (review.acceptances.last())
        .map_or_else(|| review.content_sha256.clone(), |a| a.hash.clone());
    record.hash = record.compute_hash();
    review.acceptances.push(record);
}

/// Whether the acceptances are unaltered and belong to this review.
pub fn verify_acceptances(review: &AccessReview) -> bool {
    let mut previous = review.content_sha256.as_str();
    review.acceptances.iter().all(|a| {
        let good = a.hash == a.compute_hash() && a.previous_hash == previous;
        previous = &a.hash;
        good
    })
}

impl AccessReview {
    /// Every limit that may hide access, accepted or not.
    pub fn all_gaps(&self) -> Vec<Gap> {
        let groups = self
            .groups
            .iter()
            .filter(|g| g.status != GroupStatus::Expanded)
            .map(|g| {
                let (kind, reasons) = if g.has_gap() {
                    (GapKind::UnreadGroups, self.unread_group(g))
                } else {
                    (GapKind::UnverifiedGroups, vec![Notice::NestedGroupsCaveat])
                };
                Gap {
                    kind,
                    server: Some(g.server.clone()),
                    database: None,
                    group: Some(g.group.clone()),
                    change: None,
                    reasons,
                }
            });
        let warnings = self
            .warnings
            .iter()
            .filter(|w| w.level == WarningLevel::MayHide)
            .map(|w| Gap {
                // A file could carry a level its message does not have; it still counts.
                kind: w.message.may_hide().unwrap_or(GapKind::UnlistedRights),
                server: w.server.clone(),
                database: w.database.clone(),
                group: None,
                change: None,
                reasons: vec![w.message.clone()],
            });
        groups.chain(warnings).collect()
    }

    /// What it means that this group was not read, and why it was not.
    fn unread_group(&self, group: &GroupExpansion) -> Vec<Notice> {
        let name = group.group.clone();
        let mut out = vec![if group.status == GroupStatus::Partial {
            Notice::UnreadGroupPartly { group: name }
        } else {
            Notice::UnreadGroup { group: name }
        }];
        let rows = || {
            self.items.iter().filter(|i| {
                i.server == group.server
                    && i.database.is_none()
                    && i.principal.eq_ignore_ascii_case(&group.group)
            })
        };
        let full = |right: &str| matches!(right, "sysadmin" | "CONTROL SERVER");
        let rules_the_server = |i: &AccessItem| {
            !i.denied && (full(&i.entitlement) || i.elevation_source.as_deref().is_some_and(full))
        };
        if rows().any(rules_the_server) {
            out.push(Notice::UnreadGroupFullControl {
                server: group.server.clone(),
            });
        }
        if rows().any(|i| {
            i.kind == AssignmentKind::Account
                && (i.has_flag(AccountFlag::Disabled) || i.has_flag(AccountFlag::CannotConnect))
        }) {
            out.push(Notice::UnreadGroupShutOut {
                group: group.group.clone(),
            });
        }
        out.extend(group.notes.iter().cloned());
        out
    }

    pub fn acceptance_of(&self, gap: &Gap) -> Option<&Acceptance> {
        self.acceptances.iter().find(|a| a.covers(gap))
    }

    /// Every acceptance of a server that answered with another name.
    pub fn accepted_servers(&self) -> impl Iterator<Item = (&ServerChange, &Acceptance)> {
        (self.acceptances.iter()).flat_map(|a| a.servers.iter().map(move |s| (s, a)))
    }

    /// The acceptance that covers what this notice says, when it is about such a server.
    pub(super) fn server_accepted(&self, notice: &Notice) -> Option<Notice> {
        let change = ServerChange::of(notice)?;
        self.accepted_servers()
            .find(|(s, _)| **s == change)
            .map(|(s, a)| a.of_server(s))
    }

    pub fn open_gaps(&self) -> Vec<Gap> {
        let mut gaps = self.all_gaps();
        gaps.retain(|g| self.acceptance_of(g).is_none());
        gaps
    }

    /// Whether a server or database asked for could not be read. Nobody can accept that away.
    pub fn has_unread(&self) -> bool {
        self.scopes.iter().any(|s| s.state != ScopeState::Complete)
            || self
                .warnings
                .iter()
                .any(|w| w.level == WarningLevel::Incomplete)
    }

    pub fn is_incomplete(&self) -> bool {
        self.has_unread() || !self.open_gaps().is_empty()
    }
}
