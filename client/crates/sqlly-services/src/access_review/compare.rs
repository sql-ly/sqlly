//! What changed between two reviews. Something missing is only called removed when both sides were
//! fully read; otherwise the change is reported as unconfirmed.
//!
//! This compares assignments, not what each account can do in the end. "Removed" says that a grant
//! is gone. When the review shows that the account still has the access, or may get it another way,
//! that is said instead.
//!
//! "Removed" and "unchanged" say that nobody gained by it, so both need proof. A restriction that is
//! gone, or no longer reaches someone, is an escalation without asking what it held back. When a
//! review could not show a restriction, that is reported and nothing passes as unchanged.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::decisions::current_decisions;
use super::gaps::{Acceptance, Gap, GapKind, ServerChange};
use super::items::{Family, MYSQL_ALL, MYSQL_EVERY, MYSQL_GLOBAL};
use super::model::*;
use super::notice::Notice;
use super::restrictions::{
    another_account_matches, concerning, has_restrictions, held_by_group, held_by_role,
    is_deny_role, is_denying, rivals,
};
use super::revoke::{
    RowRules, Target, given_by_role, holder_of, is_fixed_role, membership_of, owns_database,
    roles_on_the_way, signs_in, sources, still_reaches, with_logins,
};
use crate::security_simulator::PrincipalKind;
use crate::security_simulator::adapters::MARIADB_LOCKS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// Someone who already had access now has a stronger right, or a DENY that held them back
    /// is gone, or a disabled account is enabled again.
    Escalated,
    Added,
    /// A person joined a directory group that holds access.
    MemberAdded,
    /// The grant is gone, and the same or a wider right still reaches the account another way.
    AccessStays,
    Removed,
    MemberRemoved,
    /// The grant is gone, and a rule of the server may have given more in its place.
    EffectUnknown,
    /// New here, but the earlier review did not fully read this place.
    UnconfirmedAddition,
    /// Missing here, but this review did not read all of this server, or another one answered.
    UnconfirmedRemoval,
}

impl ChangeKind {
    pub const ALL: [ChangeKind; 9] = [
        Self::Escalated,
        Self::Added,
        Self::MemberAdded,
        Self::AccessStays,
        Self::Removed,
        Self::MemberRemoved,
        Self::EffectUnknown,
        Self::UnconfirmedAddition,
        Self::UnconfirmedRemoval,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Self::Escalated => "escalated",
            Self::Added => "added",
            Self::MemberAdded => "member_added",
            Self::AccessStays => "still_has_access",
            Self::EffectUnknown => "effect_unknown",
            Self::Removed => "removed",
            Self::MemberRemoved => "member_removed",
            Self::UnconfirmedAddition => "unconfirmed_addition",
            Self::UnconfirmedRemoval => "unconfirmed_removal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub kind: ChangeKind,
    pub server: String,
    pub database: Option<String>,
    /// The account, or the person for a membership change.
    pub principal: String,
    /// The right, or the group for a membership change.
    pub entitlement: String,
    pub resource: Option<String>,
    /// Columns taken out of the right on `resource`, which names them too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except: Vec<String>,
    pub elevation: Elevation,
    /// Why it is listed, when the kind alone does not say.
    pub detail: Vec<Notice>,
    /// The assignment in the review it appears in; `None` for membership changes.
    pub item_key: Option<String>,
    /// The approval that covers this change, from the expected-changes list.
    pub expected: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    pub baseline: BaselineRef,
    pub changes: Vec<Change>,
    /// Items the earlier review marked for revoking that are still here.
    pub outstanding_revokes: Vec<String>,
    pub unchanged: usize,
    /// Differences in how the two reviews were taken that affect how to read the changes.
    pub notes: Vec<Notice>,
}

impl Change {
    /// The kind to hold it against. Once someone accepted that another server answered, a row that
    /// is gone counts as removed, although it stays listed as not confirmed.
    pub fn counts_as(&self) -> ChangeKind {
        let accepted = |n: &Notice| matches!(n, Notice::ServerChangeAccepted { .. });
        if self.kind != ChangeKind::UnconfirmedRemoval || !self.detail.iter().any(accepted) {
            self.kind
        } else if self.item_key.is_some() || self.detail.contains(&Notice::BuiltInChanged) {
            ChangeKind::Removed
        } else {
            ChangeKind::MemberRemoved
        }
    }

    /// `resource` without the columns in `except`.
    pub fn resource_without_except(&self) -> &str {
        let resource = self.resource.as_deref().unwrap_or_default();
        resource
            .strip_suffix(&except_text(&self.except))
            .unwrap_or(resource)
    }
}

fn except_text(columns: &[String]) -> String {
    if columns.is_empty() {
        String::new()
    } else {
        format!(" except ({})", columns.join(", "))
    }
}

impl Comparison {
    /// Changes of these kinds that no approval covers.
    pub fn unexpected(&self, kinds: &[ChangeKind]) -> Vec<&Change> {
        self.changes
            .iter()
            .filter(|c| c.expected.is_none() && kinds.contains(&c.counts_as()))
            .collect()
    }

    pub fn count(&self, kind: ChangeKind) -> usize {
        self.changes.iter().filter(|c| c.kind == kind).count()
    }

    /// Whether anything stays open that nobody has accepted. Rights that are only missing from
    /// `current` because of a limit accepted there do not count.
    pub fn has_unconfirmed(&self, current: &AccessReview) -> bool {
        let unknown = |n: &Notice| {
            matches!(
                n,
                Notice::EarlierRestrictionsUnknown { .. }
                    | Notice::OlderFormat { .. }
                    | Notice::RowPoliciesChanged { .. }
            ) || (ServerChange::of(n).is_some() && current.server_accepted(n).is_none())
        };
        self.notes.iter().any(unknown)
            || self.changes.iter().any(|c| match c.kind {
                ChangeKind::UnconfirmedAddition | ChangeKind::EffectUnknown => true,
                ChangeKind::UnconfirmedRemoval => !hidden_by_accepted_limit(current, c),
                _ => false,
            })
    }

    /// Servers that answered with another name than in the earlier review, accepted or not.
    pub fn server_gaps(&self) -> Vec<Gap> {
        let gap = |n: &Notice| {
            let change = ServerChange::of(n)?;
            Some(Gap {
                kind: GapKind::OtherServer,
                server: Some(change.server.clone()),
                database: None,
                group: None,
                change: Some(change),
                reasons: vec![n.clone()],
            })
        };
        self.notes.iter().filter_map(gap).collect()
    }

    /// Those of them that nobody has accepted.
    pub fn open_servers(&self) -> Vec<ServerChange> {
        let accepted = |c: &ServerChange| {
            self.notes.iter().any(|n| {
                matches!(n, Notice::ServerChangeAccepted { server, now, before, .. }
                    if *server == c.server && *now == c.now && *before == c.before)
            })
        };
        let mut open: Vec<_> = (self.server_gaps().into_iter())
            .filter_map(|g| g.change)
            .collect();
        open.retain(|c| !accepted(c));
        open
    }

    /// Whether this acceptance says something about this comparison. One of another server is
    /// about the two reviews that were compared then.
    pub fn concerns(&self, acceptance: &Acceptance) -> bool {
        let here = |c: &ServerChange| ServerChange::among(c, &self.notes);
        acceptance.servers.is_empty() || acceptance.servers.iter().any(here)
    }

    /// What to say instead of "No changes" when there are none in the list and that is not all.
    pub fn no_changes_but(&self, current: &AccessReview) -> Option<Notice> {
        let policies = |n: &Notice| matches!(n, Notice::RowPoliciesChanged { .. });
        if self.notes.iter().any(policies) {
            Some(Notice::OnlyRowPolicies)
        } else if current.is_incomplete()
            || !current.all_gaps().is_empty()
            || !self.server_gaps().is_empty()
            || self.has_unconfirmed(current)
        {
            Some(Notice::NoChangesInWhatWasRead)
        } else {
            None
        }
    }
}

/// A change someone approved in advance. `*` matches anything; a blank field matches only blank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedChange {
    /// Approving a new right does not approve a later escalation of it, so the kind is exact.
    kind: ChangeKind,
    server: String,
    database: String,
    principal: String,
    entitlement: String,
    resource: String,
    reason: String,
    /// Last day the approval holds, `YYYY-MM-DD`.
    expires: Option<String>,
}

impl ExpectedChange {
    fn covers(&self, change: &Change, today: &str) -> bool {
        let matches =
            |pattern: &str, value: &str| pattern == "*" || pattern.eq_ignore_ascii_case(value);
        self.kind == change.counts_as()
            && self.expires.as_deref().is_none_or(|e| today <= e)
            && matches(&self.server, &change.server)
            && matches(&self.database, change.database.as_deref().unwrap_or(""))
            && matches(&self.principal, &change.principal)
            && matches(&self.entitlement, &change.entitlement)
            && matches(&self.resource, change.resource.as_deref().unwrap_or(""))
    }
}

/// The kinds a person can approve. What is not known is a gap in the review, not a change.
const APPROVABLE: [ChangeKind; 6] = [
    ChangeKind::Added,
    ChangeKind::Escalated,
    ChangeKind::MemberAdded,
    ChangeKind::AccessStays,
    ChangeKind::Removed,
    ChangeKind::MemberRemoved,
];

/// Parses `server,database,principal,entitlement,resource,reason,expires,change`. The last two are
/// optional; without a kind of change, an approval covers `added` only.
pub fn parse_expected_changes(text: &str) -> Result<Vec<ExpectedChange>, String> {
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.trim_start_matches('\u{feff}').as_bytes());
    let headers = reader
        .headers()
        .map_err(|e| format!("cannot read the header row: {e}"))?
        .clone();
    let column = |name: &str| headers.iter().position(|h| h.eq_ignore_ascii_case(name));
    let mut required = Vec::new();
    for name in [
        "server",
        "database",
        "principal",
        "entitlement",
        "resource",
        "reason",
    ] {
        required.push(column(name).ok_or_else(|| format!("the header row has no {name} column"))?);
    }
    let expires_col = column("expires");
    let change_col = column("change");
    let mut out = Vec::new();
    for (n, record) in reader.records().enumerate() {
        let line = n + 2;
        let record = record.map_err(|e| format!("line {line}: {e}"))?;
        if record.iter().all(str::is_empty) {
            continue;
        }
        let get = |n: usize| record.get(required[n]).unwrap_or("").to_string();
        let expires = expires_col
            .and_then(|c| record.get(c))
            .filter(|e| !e.is_empty())
            .map(|e| {
                chrono::NaiveDate::parse_from_str(e, "%Y-%m-%d")
                    .map(|d| d.format("%Y-%m-%d").to_string())
                    .map_err(|_| format!("line {line}: expires must look like 2027-03-31"))
            })
            .transpose()?;
        let kind = match change_col.and_then(|c| record.get(c)).unwrap_or("") {
            "" => ChangeKind::Added,
            raw => {
                let wanted = raw.to_ascii_lowercase().replace([' ', '-'], "_");
                APPROVABLE
                    .into_iter()
                    .find(|k| k.code() == wanted)
                    .ok_or_else(|| {
                        let known: Vec<&str> = APPROVABLE.iter().map(|k| k.code()).collect();
                        format!(
                            "line {line}: change must be one of {}, not {raw}",
                            known.join(", ")
                        )
                    })?
            }
        };
        let entry = ExpectedChange {
            kind,
            server: get(0),
            database: get(1),
            principal: get(2),
            entitlement: get(3),
            resource: get(4),
            reason: get(5),
            expires,
        };
        if entry.principal.is_empty() || entry.entitlement.is_empty() {
            return Err(format!(
                "line {line}: principal and entitlement are required"
            ));
        }
        if entry.principal == "*" && entry.entitlement == "*" {
            return Err(format!(
                "line {line}: principal and entitlement cannot both be *; that would approve everything"
            ));
        }
        if entry.reason.is_empty() {
            return Err(format!(
                "line {line}: give the reason this change is expected"
            ));
        }
        out.push(entry);
    }
    Ok(out)
}

/// `today` is `YYYY-MM-DD`; approvals past their last day no longer apply.
pub fn compare_reviews(
    baseline: &AccessReview,
    current: &AccessReview,
    expected: &[ExpectedChange],
    today: &str,
) -> Comparison {
    let (baseline, current) = (with_logins(baseline), with_logins(current));
    let (baseline, current) = (&baseline, &current);
    let before: BTreeMap<&str, &AccessItem> =
        baseline.items.iter().map(|i| (i.key.as_str(), i)).collect();
    let after: BTreeMap<&str, &AccessItem> =
        current.items.iter().map(|i| (i.key.as_str(), i)).collect();
    // The strongest right each account held anywhere on a server.
    let mut strongest: BTreeMap<(&str, &str), Elevation> = BTreeMap::new();
    for item in baseline.items.iter().filter(|i| !i.denied) {
        let held = strongest
            .entry((item.server.as_str(), item.principal_id.as_str()))
            .or_default();
        *held = (*held).max(item.elevation);
    }

    let mut changes = Vec::new();
    let mut unchanged = 0;
    let (was, is) = (Side::of(baseline), Side::of(current));
    let accounts: BTreeSet<Account> = current
        .items
        .iter()
        .filter(|i| i.kind == AssignmentKind::Account)
        .map(account_of)
        .collect();
    for (key, item) in &after {
        let Some(old) = before.get(key) else {
            // One row stood for every global privilege; naming the ones left adds nothing.
            if was.part_of_all(item) {
                continue;
            }
            // The earlier review could not have shown it. The notes say so.
            if item.exception && baseline.is_older_format() {
                continue;
            }
            if let Some(reason) = unread_item(baseline, item) {
                changes.push(change(
                    ChangeKind::UnconfirmedAddition,
                    item,
                    vec![Notice::AdditionUnconfirmed {
                        reason: Box::new(reason),
                    }],
                ));
                continue;
            }
            if is.takes_away(item) {
                changes.push(change(
                    ChangeKind::Removed,
                    item,
                    vec![Notice::AccessReduced],
                ));
                continue;
            }
            let held = strongest.get(&(item.server.as_str(), item.principal_id.as_str()));
            changes.push(match held {
                Some(held) if item.elevation > *held => change(
                    ChangeKind::Escalated,
                    item,
                    vec![match (*held, item.elevation) {
                        (Elevation::None, Elevation::Critical) => Notice::NowCritical,
                        (Elevation::None, _) => Notice::NowElevated,
                        _ => Notice::ElevatedToCritical,
                    }],
                ),
                _ => change(ChangeKind::Added, item, Vec::new()),
            });
            continue;
        };
        // What is true of the account is on all its rows; its own row reports it.
        let speaks = item.kind == AssignmentKind::Account || !accounts.contains(&account_of(item));
        let found = altered(&was, &is, old, item, speaks);
        if found.gained.is_empty() && found.unknown.is_empty() && found.effect.is_empty() {
            unchanged += 1;
        }
        if !found.gained.is_empty() {
            changes.push(change(ChangeKind::Escalated, item, found.gained));
        } else if let Some(reason) = found.unknown.into_iter().next() {
            changes.push(unconfirmed_removal(item, reason));
        } else if let Some(why) = found.effect.into_iter().next() {
            changes.push(change(ChangeKind::EffectUnknown, item, vec![why]));
        }
    }
    for (key, item) in &before {
        if after.contains_key(key) || is.part_of_all(item) {
            continue;
        }
        changes.push(gone(&was, &is, item));
    }
    membership_changes(&was, &is, &mut changes);
    built_in_changes(baseline, current, &mut changes);
    doubt_removals(baseline, current, &mut changes);

    for change in &mut changes {
        change.expected = expected
            .iter()
            .find(|e| e.covers(change, today))
            .map(|e| e.reason.clone());
    }
    changes.sort_by(|a, b| {
        (
            a.kind,
            std::cmp::Reverse(a.elevation),
            &a.server,
            &a.database,
            &a.principal,
            &a.entitlement,
        )
            .cmp(&(
                b.kind,
                std::cmp::Reverse(b.elevation),
                &b.server,
                &b.database,
                &b.principal,
                &b.entitlement,
            ))
    });

    let outstanding_revokes = current_decisions(baseline)
        .into_iter()
        .filter(|(key, record)| {
            record.decision == Decision::Revoke
                && after.get(key.as_str()).is_some_and(|i| {
                    !is_shut_out(i)
                        || !another_way_in(&is, i).is_empty()
                        || !enters_anyway(&is, i).is_empty()
                })
        })
        .map(|(key, _)| key)
        .collect();
    let mut notes = notes(&was, current);
    let places = changed_policies(baseline, current);
    if !places.is_empty() {
        notes.push(Notice::RowPoliciesChanged { places });
    }
    let gone = [
        ChangeKind::AccessStays,
        ChangeKind::Removed,
        ChangeKind::MemberRemoved,
        ChangeKind::EffectUnknown,
    ];
    if changes.iter().any(|c| gone.contains(&c.kind)) {
        notes.push(Notice::RemovedMeansGrant);
    }
    Comparison {
        baseline: BaselineRef {
            review_id: baseline.id.clone(),
            library_copy_id: baseline.library_copy.as_ref().map(|c| c.id.clone()),
            name: baseline.name.clone(),
            finished_at_utc: baseline.finished_at_utc.clone(),
            content_sha256: baseline.content_sha256.clone(),
        },
        changes,
        outstanding_revokes,
        unchanged,
        notes,
    }
}

/// An account that can no longer sign in. Revoking an account disables it, so its row stays.
fn is_shut_out(item: &AccessItem) -> bool {
    item.kind == AssignmentKind::Account
        && (item.has_flag(AccountFlag::Disabled) || item.has_flag(AccountFlag::CannotConnect))
}

type Account<'a> = (&'a str, Option<&'a str>, &'a str);

fn account_of(item: &AccessItem) -> Account<'_> {
    (
        item.server.as_str(),
        item.database.as_deref(),
        item.principal_id.as_str(),
    )
}

/// One of the two reviews, with its servers as they were found.
struct Side<'a> {
    review: &'a AccessReview,
    servers: BTreeMap<&'a str, Target<'a>>,
    /// The `ALL PRIVILEGES` row of the MySQL accounts for which it stands for every global right.
    full: BTreeMap<(&'a str, &'a str), &'a AccessItem>,
}

impl<'a> Side<'a> {
    fn of(review: &'a AccessReview) -> Self {
        Self {
            review,
            servers: review
                .servers
                .iter()
                .filter_map(|s| Some((s.address.as_str(), Target::as_found(review, &s.address)?)))
                .collect(),
            full: review
                .items
                .iter()
                .filter(|i| is_mysql_global(i) && i.entitlement_id == MYSQL_ALL)
                .map(|i| ((i.server.as_str(), i.principal_id.as_str()), i))
                .collect(),
        }
    }

    fn server(&self, item: &AccessItem) -> Option<&Target<'a>> {
        self.servers.get(item.server.as_str())
    }

    fn has_restrictions(&self, item: &AccessItem) -> bool {
        self.server(item).is_none_or(|t| has_restrictions(t.family))
    }

    fn takes_away(&self, item: &AccessItem) -> bool {
        item.denied
            || self
                .server(item)
                .is_some_and(|t| is_deny_role(t.family, item))
    }

    /// Whether the one row for all global rights says that the account has this one.
    fn part_of_all(&self, item: &AccessItem) -> bool {
        is_mysql_global(item)
            && self
                .full
                .get(&(item.server.as_str(), item.principal_id.as_str()))
                .is_some_and(|all| {
                    (all.can_grant || !item.can_grant)
                        && (MYSQL_EVERY.contains(&item.entitlement_id.as_str())
                            || all.includes.contains(&item.entitlement_id))
                })
    }

    /// Why this review may have missed a restriction at this place, or anywhere on the server.
    fn may_miss_restriction(&self, item: &AccessItem) -> Option<Notice> {
        if !self.has_restrictions(item) {
            return None;
        }
        if self.review.is_older_format() {
            return Some(Notice::OlderFormat {
                name: self.review.name.clone(),
            });
        }
        unread(self.review, &item.server, item.database.as_deref())
            .or_else(|| unread(self.review, &item.server, None))
    }
}

fn unconfirmed_removal(item: &AccessItem, reason: Notice) -> Change {
    change(
        ChangeKind::UnconfirmedRemoval,
        item,
        vec![Notice::RemovalUnconfirmed {
            reason: Box::new(reason),
        }],
    )
}

/// What to call a row that is no longer there. It is only "removed" when losing it cannot have given
/// anyone anything.
fn gone(was: &Side, is: &Side, item: &AccessItem) -> Change {
    let gone_database = item.database.as_ref().is_some_and(|db| {
        is.review.servers.iter().any(|s| {
            s.address == item.server
                && !s.databases_seen.is_empty()
                && !s.databases_seen.contains(db)
                && !warned(is.review, &s.address, |n| *n == Notice::DatabaseListPartial)
        })
    });
    let escalated = |why| change(ChangeKind::Escalated, item, vec![why]);
    if gone_database {
        return change(ChangeKind::Removed, item, vec![Notice::DatabaseGone]);
    }
    if let Some(reason) = unread_item(is.review, item) {
        return unconfirmed_removal(item, reason);
    }
    if item.exception && is.review.is_older_format() {
        return change(
            ChangeKind::UnconfirmedRemoval,
            item,
            vec![Notice::OlderFormat {
                name: is.review.name.clone(),
            }],
        );
    }
    if item.exception {
        return escalated(Notice::ExceptionRemoved);
    }
    if item.denied {
        return escalated(Notice::DenyRemoved);
    }
    if was.takes_away(item) {
        return escalated(Notice::RestrictionLeft);
    }
    let removed = || match effect_unknown(was, is, item) {
        Some(why) => change(ChangeKind::EffectUnknown, item, vec![why]),
        None => change(ChangeKind::Removed, item, Vec::new()),
    };
    let stays = || {
        let ways = match (was.server(item), is.server(item)) {
            (Some(was), Some(is)) => still_reaches(was, is, item),
            _ => Vec::new(),
        };
        (!ways.is_empty()).then(|| {
            change(
                ChangeKind::AccessStays,
                item,
                vec![Notice::AccessStays { ways }],
            )
        })
    };
    match item.kind {
        AssignmentKind::RoleMembership => {
            let held = was.server(item).map(|t| held_by_role(t, item));
            if held.is_some_and(|h| !h.is_empty()) {
                return escalated(Notice::RestrictionLeft);
            }
        }
        AssignmentKind::Permission => {
            // Another grant that still exists may be the one that counts now.
            let steps_in = was.server(item).is_some_and(|t| {
                let there = |r: &&AccessItem| is.review.items.iter().any(|i| i.key == r.key);
                rivals(t, item).iter().any(there)
            }) || is.server(item).is_some_and(|t| !rivals(t, item).is_empty());
            if steps_in {
                return escalated(Notice::OtherMatchApplies);
            }
        }
        AssignmentKind::Account => {
            if is
                .server(item)
                .is_some_and(|t| another_account_matches(t, item))
            {
                return escalated(Notice::OtherMatchApplies);
            }
            let ways = another_way_in(is, item);
            if !ways.is_empty() {
                return escalated(Notice::AnotherWayIn { ways });
            }
            let ways = enters_anyway(is, item);
            if !ways.is_empty() {
                return change(
                    ChangeKind::AccessStays,
                    item,
                    vec![Notice::AccessStays { ways }],
                );
            }
            // Who may still come in is known only when the server's own accounts were read.
            if let Some(reason) = unread(is.review, &item.server, None)
                && was.has_restrictions(item)
            {
                return unconfirmed_removal(item, reason);
            }
            return removed();
        }
        // Nobody is held back by owning something, or by a PostgreSQL attribute.
        AssignmentKind::Ownership | AssignmentKind::Attribute => {
            return stays().unwrap_or_else(removed);
        }
    }
    if let Some(stays) = stays() {
        return stays;
    }
    match was.may_miss_restriction(item) {
        Some(Notice::OlderFormat { name }) => change(
            ChangeKind::UnconfirmedRemoval,
            item,
            vec![Notice::OlderFormat { name }],
        ),
        Some(reason) => unconfirmed_removal(item, reason),
        None => removed(),
    }
}

/// Who else the person behind this SQL Server account may come in as, now that it is gone or off: a
/// Windows group they may be in, or guest for a login that has no user here any more.
fn another_way_in(is: &Side, item: &AccessItem) -> Vec<String> {
    let Some(target) = is.server(item).filter(|t| t.family == Family::SqlServer) else {
        return Vec::new();
    };
    if item.kind != AssignmentKind::Account || item.principal_kind == PrincipalKind::Group {
        return Vec::new();
    }
    let open =
        |i: &AccessItem| i.kind == AssignmentKind::Account && i.key != item.key && !is_shut_out(i);
    let mut ways: Vec<String> = is
        .review
        .groups
        .iter()
        .filter(|g| g.server == item.server)
        .filter(|g| {
            // Without the domain in its name the account is not one Windows knows.
            let windows = item
                .login
                .as_deref()
                .unwrap_or(&item.principal)
                .contains(['\\', '@']);
            windows
                && (membership_of(target, g, item).is_some() || g.status != GroupStatus::Expanded)
        })
        .filter(|g| {
            target.items().any(|i| {
                open(i)
                    && i.principal.eq_ignore_ascii_case(&g.group)
                    && (i.database.is_none() || i.database == item.database)
            })
        })
        .map(|g| g.group.clone())
        .collect();
    if let (Some(database), Some(login)) = (&item.database, &item.login) {
        let id = format!("server:{login}");
        let signs_in = target.items().any(|i| i.principal_id == id && open(i));
        let user_left = target
            .items()
            .any(|i| i.key == item.key && i.kind == AssignmentKind::Account);
        let guest = target.items().any(|i| {
            open(i)
                && i.database.as_ref() == Some(database)
                && i.principal_id.eq_ignore_ascii_case("guest")
        }) || matches!(database.as_str(), "master" | "msdb" | "tempdb");
        if signs_in && guest && !user_left {
            ways.push("guest".to_string());
        }
    }
    ways.sort();
    ways.dedup();
    ways
}

/// Rights of a SQL Server login that let it into this database without a user of its own.
fn enters_anyway(is: &Side, item: &AccessItem) -> Vec<String> {
    let Some(target) = is.server(item).filter(|t| t.family == Family::SqlServer) else {
        return Vec::new();
    };
    if item.database.is_none() || !signs_in(target, item) {
        return Vec::new();
    }
    let from = sources(target, item);
    target
        .items()
        .filter(|i| !i.denied)
        .filter(|i| {
            if owns_database(i) {
                return i.database == item.database;
            }
            i.database.is_none()
                && matches!(
                    i.entitlement_id.as_str(),
                    "CONNECT ANY DATABASE" | "CONTROL SERVER" | "server:sysadmin"
                )
        })
        .filter(|i| from.contains_key(&holder_of(target.family, i)))
        .map(|i| format!("{} ({})", i.describe(), i.principal))
        .take(NAMED)
        .collect()
}

/// Rules of the server under which losing this may have given more. `None` when what they depend on
/// was read and does not apply.
fn effect_unknown(was: &Side, is: &Side, item: &AccessItem) -> Option<Notice> {
    let (before, now) = (was.server(item)?, is.server(item)?);
    if matches!(
        item.kind,
        AssignmentKind::RoleMembership | AssignmentKind::Permission
    ) {
        let why = rows_may_open([before.row_rules(item), now.row_rules(item)]);
        if why.is_some() {
            return why;
        }
    }
    let mut names = before.sign_in_roles(item);
    names.extend(now.sign_in_roles(item));
    names.sort();
    names.dedup();
    if !names.is_empty() {
        return Some(Notice::SignInRulesMayOpen { names });
    }
    if item.kind == AssignmentKind::RoleMembership
        && now.family == Family::Postgres
        && !(before.sign_in_rules_read() && now.sign_in_rules_read())
    {
        return Some(Notice::SignInRulesUnread);
    }
    let mut lost = vec![item.clone()];
    if item.kind == AssignmentKind::RoleMembership {
        lost.extend(given_by_role(before, item));
    }
    let accounts = if lost.iter().any(keeps_others_out) {
        may_take_over(now, item)
    } else {
        Vec::new()
    };
    if !accounts.is_empty() {
        return Some(Notice::MayBeTakenOver { accounts });
    }
    if item.kind != AssignmentKind::RoleMembership {
        return None;
    }
    if another_account_matches(now, item) {
        return Some(Notice::OtherMatchApplies);
    }
    let still_there = now
        .items()
        .any(|i| i.principal_id == item.principal_id && !i.has_flag(AccountFlag::Disabled));
    if !still_there {
        return None;
    }
    roles_on_the_way(before, item)
        .into_iter()
        .find(|r| is_fixed_role(before, r))
        .map(|r| Notice::FixedRoleGone {
            role: r.entitlement,
        })
}

/// Policies, or places where they were not read, that may show more rows to someone who has less.
fn rows_may_open(both: [RowRules; 2]) -> Option<Notice> {
    for rules in both {
        if !rules.policies.is_empty() {
            let mut policies = rules.policies;
            policies.truncate(NAMED);
            return Some(Notice::RowPoliciesMayOpen { policies });
        }
        let mut places = rules.unread;
        places.extend(rules.left_out);
        if !places.is_empty() {
            return Some(Notice::RowPoliciesUnread { places });
        }
    }
    None
}

/// Whether other accounts may not change one that has this right.
fn keeps_others_out(right: &AccessItem) -> bool {
    right.database.is_none()
        && (right.elevation == Elevation::Critical
            || matches!(right.entitlement_id.as_str(), "SYSTEM_USER" | "SUPERUSER"))
}

/// Accounts that may change passwords, while the one that lost the right is still there.
fn may_take_over(is: &Target, item: &AccessItem) -> Vec<String> {
    let exists = is.items().any(|i| match i.kind {
        AssignmentKind::Account => i.principal_id == item.principal_id,
        // A role that gave it to its members.
        AssignmentKind::RoleMembership => i.entitlement_id == item.principal_id,
        _ => false,
    });
    if !exists {
        return Vec::new();
    }
    let changes_accounts = |i: &AccessItem| {
        let right = i.entitlement_id.as_str();
        match is.family {
            Family::SqlServer => matches!(right, "server:securityadmin" | "ALTER ANY LOGIN"),
            Family::Postgres => right == "CREATEROLE",
            Family::MySql => {
                i.resource_id.as_deref() == Some(MYSQL_GLOBAL)
                    && (right == "CREATE USER"
                        || right == MYSQL_ALL && !i.includes.iter().any(|r| r == "SYSTEM_USER"))
            }
            Family::Oracle => right == "ALTER USER",
        }
    };
    let names: BTreeSet<String> = is
        .items()
        .filter(|i| !i.denied && i.principal_id != item.principal_id && changes_accounts(i))
        .map(|i| i.principal.clone())
        .collect();
    names.into_iter().take(NAMED).collect()
}

/// Names in one notice.
const NAMED: usize = 5;

#[derive(Default)]
struct Altered {
    /// Changes that give, or may give, more.
    gained: Vec<Notice>,
    /// Something that held the account back and cannot be read this time.
    unknown: Vec<Notice>,
    /// Rules of the server under which this may have given more.
    effect: Vec<Notice>,
}

/// What is different about an assignment both reviews have. Every field is named, so a new one does
/// not compile until someone decides what a change of it means.
fn altered(was: &Side, is: &Side, old: &AccessItem, new: &AccessItem, speaks: bool) -> Altered {
    let AccessItem {
        // The key is made of these, so they are the same.
        key: _,
        server: _,
        database: _,
        kind,
        principal_id: _,
        entitlement_id: _,
        resource_id: _,
        columns: _,
        denied,
        exception: _,
        // How the ids above are written out.
        principal: _,
        entitlement,
        resource: _,
        principal_kind,
        activation,
        includes,
        can_grant,
        elevation,
        elevation_source,
        flags,
        facts,
        grantors,
        // The owner has a row of its own.
        resource_owner: _,
        login,
        // Each way in is a right with a row of its own, or the CannotConnect flag.
        connects_through: _,
        // `flag_read` looks at this.
        connection_unknown: _,
    } = new;
    let mut found = Altered::default();
    if !denied && *elevation > old.elevation {
        let entitlement = entitlement.clone();
        let critical = *elevation == Elevation::Critical;
        found
            .gained
            .push(match (elevation_source.clone(), critical) {
                (Some(source), true) => Notice::RoleNowCritical {
                    entitlement,
                    source,
                },
                (Some(source), false) => Notice::RoleNowElevated {
                    entitlement,
                    source,
                },
                (None, true) => Notice::RightNowCritical { entitlement },
                (None, false) => Notice::RightNowElevated { entitlement },
            });
    }
    if *can_grant && !old.can_grant {
        found.gained.push(Notice::CanNowGrant);
    }
    let more: Vec<String> = includes
        .iter()
        .filter(|r| !old.includes.contains(r))
        .cloned()
        .collect();
    // An older review does not record either; the notes say so.
    if !more.is_empty() && !was.review.is_older_format() {
        found.gained.push(Notice::AlsoIncludes { rights: more });
    }
    if !was.review.is_older_format() && !is.review.is_older_format() {
        let Activation {
            automatic,
            by_switching,
        } = activation.unwrap_or(ALWAYS);
        let before = old.activation.unwrap_or(ALWAYS);
        if automatic && !before.automatic {
            found.gained.push(Notice::RoleNowApplies);
        } else if by_switching && !before.by_switching {
            found.gained.push(Notice::RoleCanBeSwitchedOn);
        }
        let less = before.automatic && !automatic || before.by_switching && !by_switching;
        if less
            && was
                .server(old)
                .is_some_and(|t| !held_by_role(t, old).is_empty())
        {
            found.gained.push(Notice::RestrictionLeft);
        }
        if less
            && is
                .server(new)
                .is_some_and(|t| another_account_matches(t, new))
        {
            found.effect.push(Notice::OtherMatchApplies);
        }
    }
    // A second grant of the same right does not have the first one's columns taken out of it.
    if *kind == AssignmentKind::Permission && !denied {
        let more: Vec<String> = grantors
            .iter()
            .filter(|g| !old.grantors.contains(g))
            .cloned()
            .collect();
        let held_back = |s: &Side, i| {
            s.server(i)
                .is_some_and(|t| t.family == Family::SqlServer && !concerning(t, i).is_empty())
        };
        if !more.is_empty() && (held_back(was, old) || held_back(is, new)) {
            found.gained.push(Notice::AlsoGrantedBy { grantors: more });
        }
    }
    if !speaks {
        return found;
    }
    // Who the account is comes from reads of its own. When one failed, this may not be a change.
    let unread_there = [was.review, is.review].into_iter().find_map(|r| {
        unread(r, &new.server, new.database.as_deref()).or_else(|| unread(r, &new.server, None))
    });
    let mut differs = |notice: Notice| match &unread_there {
        Some(reason) => found.unknown.push(reason.clone()),
        None => found.gained.push(notice),
    };
    if *principal_kind != old.principal_kind {
        differs(Notice::KindChanged {
            before: old.principal_kind.code().to_string(),
            now: principal_kind.code().to_string(),
        });
    }
    if let Some(now) = login
        && old.login.as_ref() != Some(now)
    {
        differs(Notice::LoginChanged {
            before: old.login.clone().unwrap_or_else(|| "-".to_string()),
            now: now.clone(),
        });
    }
    let AccountFacts {
        created,
        // Dates that move in normal use. An expiry that has passed is the Expired flag.
        last_login: _,
        password_changed: _,
        expires: _,
    } = facts;
    if let (Some(before), Some(now)) = (&old.facts.created, created)
        && before != now
    {
        differs(Notice::CreatedAgain {
            before: before.clone(),
            now: now.clone(),
        });
    }
    if *kind == AssignmentKind::Account {
        for flag in &old.flags {
            let Some(ended) = held_back_by_flag(*flag) else {
                continue;
            };
            if flags.contains(flag) {
                continue;
            }
            if flag_read(is.review, new, *flag) {
                found.gained.push(ended);
            } else {
                found.unknown.push(
                    unread(is.review, &new.server, new.database.as_deref())
                        .unwrap_or(Notice::NotFullyRead),
                );
            }
        }
    }
    if flags.contains(&AccountFlag::Public) && !old.has_flag(AccountFlag::Public) {
        found.gained.push(Notice::NowForEveryone);
    }
    found
}

/// Without a record of it, a role works in every session.
const ALWAYS: Activation = Activation {
    automatic: true,
    by_switching: true,
};

/// What it means for the account that this flag is no longer there. `None` when the flag held
/// nobody back.
fn held_back_by_flag(flag: AccountFlag) -> Option<Notice> {
    match flag {
        AccountFlag::Disabled => Some(Notice::WasDisabled),
        AccountFlag::Expired => Some(Notice::WasExpired),
        AccountFlag::CannotConnect => Some(Notice::CouldNotConnect),
        // The login it now has is reported.
        AccountFlag::Orphaned => None,
        // Ends by itself, so the access was there all along.
        AccountFlag::TemporarilyLocked => None,
        AccountFlag::Stale
        | AccountFlag::System
        | AccountFlag::Public
        // `principal_kind` says the same.
        | AccountFlag::DirectoryGroup => None,
    }
}

/// Only MySQL and MariaDB name a resource `*.*`.
fn is_mysql_global(item: &AccessItem) -> bool {
    item.kind == AssignmentKind::Permission
        && !item.denied
        && item.resource_id.as_deref() == Some(MYSQL_GLOBAL)
}

fn hidden_by_accepted_limit(current: &AccessReview, change: &Change) -> bool {
    let accepted = |which: &dyn Fn(&Gap) -> bool| {
        current
            .all_gaps()
            .iter()
            .any(|g| which(g) && current.acceptance_of(g).is_some())
    };
    // An unconfirmed change wraps the reason it is unconfirmed for.
    let detail: Vec<&Notice> = change
        .detail
        .iter()
        .flat_map(|n| match n {
            Notice::RemovalUnconfirmed { reason } | Notice::AdditionUnconfirmed { reason } => {
                vec![n, reason]
            }
            n => vec![n],
        })
        .collect();
    if let Some(other) = detail.iter().find(|n| ServerChange::of(n).is_some()) {
        return current.server_accepted(other).is_some();
    }
    if detail.contains(&&Notice::CurrentGroupUnread) {
        return accepted(&|g| {
            g.kind == GapKind::UnreadGroups
                && g.server.as_ref() == Some(&change.server)
                && g.group.as_ref() == Some(&change.entitlement)
        });
    }
    let kind = detail
        .iter()
        .find_map(|n| match n {
            Notice::CurrentGroupUnverified => Some(GapKind::UnverifiedGroups),
            n => n.may_hide(),
        })
        .or_else(|| {
            let database = change.database.as_ref()?;
            current.warnings.iter().find_map(|w| match &w.message {
                Notice::SystemDatabasesSkipped { names }
                    if w.server.as_ref() == Some(&change.server) && names.contains(database) =>
                {
                    Some(GapKind::SystemDatabases)
                }
                _ => None,
            })
        });
    kind.is_some_and(|k| accepted(&|g| g.kind == k))
}

fn change(kind: ChangeKind, item: &AccessItem, detail: Vec<Notice>) -> Change {
    Change {
        kind,
        server: item.server.clone(),
        database: item.database.clone(),
        principal: item.principal.clone(),
        entitlement: if item.denied && !item.exception {
            format!("DENY {}", item.entitlement)
        } else {
            item.entitlement.clone()
        },
        // Two columns of one table are two assignments, so name the column.
        resource: item.resource.as_ref().map(|r| {
            if item.columns.is_empty() {
                r.clone()
            } else if item.exception {
                format!("{r}{}", except_text(&item.columns))
            } else {
                format!("{r} ({})", item.columns.join(", "))
            }
        }),
        except: if item.exception {
            item.columns.clone()
        } else {
            Vec::new()
        },
        elevation: item.elevation,
        detail,
        item_key: Some(item.key.clone()),
        expected: None,
    }
}

/// Why `review` cannot say whether it had this item, or `None` when it can.
fn unread_item(review: &AccessReview, item: &AccessItem) -> Option<Notice> {
    unread(review, &item.server, item.database.as_deref()).or_else(|| {
        // These come from a read of their own, which can fail while the rest succeeds.
        item.resource_id
            .as_deref()
            .filter(|r| r.starts_with("other:"))
            .and_then(|_| other_rights_unread(review, &item.server, item.database.as_deref()))
    })
}

fn other_rights_unread(
    review: &AccessReview,
    server: &str,
    database: Option<&str>,
) -> Option<Notice> {
    review
        .warnings
        .iter()
        .find(|w| {
            matches!(w.message, Notice::OtherRightsUnread { .. })
                && w.server.as_deref() == Some(server)
                // Rights shared by a whole server are read through each of its databases.
                && (database.is_none() || w.database.is_none() || w.database.as_deref() == database)
        })
        .map(|w| w.message.clone())
}

fn unread(review: &AccessReview, server: &str, database: Option<&str>) -> Option<Notice> {
    match review.scope(server, database) {
        None => Some(Notice::PlaceNotReviewed),
        Some(s) if s.state == ScopeState::Complete => None,
        Some(s) => Some(s.reasons.first().cloned().unwrap_or(Notice::NotFullyRead)),
    }
}

fn warned(review: &AccessReview, server: &str, which: impl Fn(&Notice) -> bool) -> bool {
    review
        .warnings
        .iter()
        .any(|w| w.server.as_deref() == Some(server) && which(&w.message))
}

/// Whether `review` could have shown this flag. One that is missing because it could not be read
/// does not mean the account may sign in again.
fn flag_read(review: &AccessReview, item: &AccessItem, flag: AccountFlag) -> bool {
    let place = |which: &dyn Fn(&Notice) -> bool| {
        review
            .scope(&item.server, item.database.as_deref())
            .is_some_and(|s| s.reasons.iter().any(which))
    };
    match flag {
        AccountFlag::Disabled => !place(&|n| {
            matches!(n, Notice::OracleOwnLoginOnly { .. })
                || matches!(n, Notice::CatalogUnread { source, .. } if source == MARIADB_LOCKS)
        }),
        AccountFlag::Expired => {
            !place(&|n| matches!(n, Notice::RoleAttributesUnread { .. }))
                && !warned(review, &item.server, |n| {
                    matches!(
                        n,
                        Notice::LoginDatesUnread { .. }
                            | Notice::PasswordDatesUnread { .. }
                            | Notice::SignInDatesUnread { .. }
                    )
                })
        }
        AccountFlag::CannotConnect => {
            !item.connection_unknown
                && unread(review, &item.server, item.database.as_deref()).is_none()
        }
        _ => true,
    }
}

/// Rights that came with the server are not reviewed one by one, but one that was not there last
/// time was given by somebody. Only places both reviews read in full can say so.
fn built_in_changes(baseline: &AccessReview, current: &AccessReview, out: &mut Vec<Change>) {
    let (before, after): (BTreeSet<_>, BTreeSet<_>) = (
        baseline.built_in.iter().collect(),
        current.built_in.iter().collect(),
    );
    let known = |review: &AccessReview, right: &BuiltInRight| {
        let database = right.database.as_deref();
        unread(review, &right.server, database).is_none()
            && other_rights_unread(review, &right.server, database).is_none()
    };
    let takes_away = |r: &BuiltInRight| {
        let family = |s: &ServerRecord| {
            s.address == r.server && Family::of(s.engine) == Some(Family::SqlServer)
        };
        r.denied
            || is_denying(Family::SqlServer, &r.entitlement) && current.servers.iter().any(family)
    };
    let mut push = |kind, right: &BuiltInRight, more: Option<Notice>| {
        out.push(Change {
            kind,
            server: right.server.clone(),
            database: right.database.clone(),
            principal: right.principal.clone(),
            entitlement: if right.denied {
                format!("DENY {}", right.entitlement)
            } else {
                right.entitlement.clone()
            },
            resource: right.resource.clone(),
            except: Vec::new(),
            elevation: Elevation::None,
            detail: std::iter::once(Notice::BuiltInChanged)
                .chain(more)
                .collect(),
            item_key: None,
            expected: None,
        });
    };
    let changed =
        |mine: &BTreeSet<&BuiltInRight>, other: &BTreeSet<&BuiltInRight>| -> Vec<BuiltInRight> {
            mine.iter()
                .filter(|r| {
                    !other.contains(*r)
                        && !other.contains(&&r.in_master())
                        && known(baseline, r)
                        && known(current, r)
                })
                .map(|r| (*r).clone())
                .collect()
        };
    for right in changed(&after, &before) {
        // Taking away a DENY gives access; putting one there does not.
        if takes_away(&right) {
            push(ChangeKind::Removed, &right, Some(Notice::AccessReduced));
        } else {
            push(ChangeKind::Added, &right, None);
        }
    }
    for right in changed(&before, &after) {
        push(
            if takes_away(&right) {
                ChangeKind::Escalated
            } else {
                ChangeKind::Removed
            },
            &right,
            None,
        );
    }
}

/// A row that is missing proves a removal only when nothing this review left unread can hold it,
/// and when the same server answered: another one never had the row.
fn doubt_removals(baseline: &AccessReview, current: &AccessReview, changes: &mut [Change]) {
    for change in changes {
        let row_gone = matches!(change.kind, ChangeKind::Removed | ChangeKind::MemberRemoved)
            // Something new that takes access away was seen, so there is nothing to doubt.
            && !change.detail.contains(&Notice::AccessReduced);
        if !row_gone {
            continue;
        }
        let other_server = || {
            let server = (current.servers.iter()).find(|s| s.address == change.server)?;
            answers_differently(baseline, server)
        };
        if let Some(reason) = may_be_elsewhere(baseline, current, change).or_else(other_server) {
            change.kind = ChangeKind::UnconfirmedRemoval;
            if let Some(accepted) = current.server_accepted(&reason) {
                change.detail.insert(0, accepted);
            }
            let reason = Box::new(reason);
            change
                .detail
                .insert(0, Notice::RemovalUnconfirmed { reason });
        }
    }
}

/// What this review did not read and could hold the access that is gone. Without the server's own
/// lists that is everything. Another database counts when it may be this one under a new name:
/// when this one is no longer listed, or when the other was not there last time.
fn may_be_elsewhere(
    baseline: &AccessReview,
    current: &AccessReview,
    change: &Change,
) -> Option<Notice> {
    let server = change.server.as_str();
    let unread = |s: &&ScopeStatus| s.server == server && s.state != ScopeState::Complete;
    let warnings = || {
        current
            .warnings
            .iter()
            .filter(|w| w.level == WarningLevel::Incomplete && w.server.as_deref() == Some(server))
    };
    if current
        .scopes
        .iter()
        .any(|s| unread(&s) && s.database.is_none())
    {
        return Some(Notice::ElsewhereUnread {
            place: server.to_string(),
        });
    }
    if let Some(warning) = warnings().find(|w| w.database.is_none()) {
        return Some(warning.message.clone());
    }
    let gone_from = change.database.as_deref()?;
    let listed = |review: &AccessReview, database: &str| {
        let server = review.servers.iter().find(|s| s.address == server);
        server.is_some_and(|s| s.databases_seen.iter().any(|d| d == database))
    };
    let still_there = listed(current, gone_from);
    let not_asked_for = (current.servers.iter())
        .filter(|s| s.address == server && !still_there)
        .flat_map(|s| &s.databases_seen)
        .filter(|d| current.scope(server, Some(d.as_str())).is_none() && !listed(baseline, d));
    let database = (current.scopes.iter().filter(unread))
        .filter_map(|s| s.database.as_ref())
        .chain(warnings().filter_map(|w| w.database.as_ref()))
        .filter(|d| *d == gone_from || !still_there || !listed(baseline, d))
        .chain(not_asked_for)
        .next()?;
    Some(Notice::ElsewhereUnread {
        place: format!("{server} / {database}"),
    })
}

/// Whether another server than last time may be behind this address.
fn answers_differently(baseline: &AccessReview, server: &ServerRecord) -> Option<Notice> {
    let old = (baseline.servers.iter()).find(|s| s.address == server.address)?;
    let (before, now) = (old.reported_name.as_ref()?, server.reported_name.as_ref()?);
    (before != now).then(|| Notice::ServerAnswersDifferently {
        server: server.address.clone(),
        now: now.clone(),
        before: before.clone(),
    })
}

/// Whether being in this Windows group held its members back.
fn holds_back(side: &Side, group: &GroupExpansion) -> bool {
    side.servers
        .get(group.server.as_str())
        .is_some_and(|t| !held_by_group(t, &group.group).is_empty())
}

/// Why the earlier review may have missed a DENY that this group holds in one of the databases.
fn may_miss_restriction(review: &AccessReview, group: &GroupExpansion) -> Option<Notice> {
    if review.is_older_format() {
        return Some(Notice::OlderFormat {
            name: review.name.clone(),
        });
    }
    let unread = |s: &&ScopeStatus| s.server == group.server && s.state != ScopeState::Complete;
    review
        .scopes
        .iter()
        .find(unread)
        .map(|s| Notice::EarlierRestrictionsUnknown { place: place_of(s) })
}

fn place_of(scope: &ScopeStatus) -> String {
    match &scope.database {
        Some(db) => format!("{} / {db}", scope.server),
        None => scope.server.clone(),
    }
}

fn membership_changes(was: &Side, now: &Side, out: &mut Vec<Change>) {
    let (baseline, current) = (was.review, now.review);
    let people = |g: &GroupExpansion| -> BTreeMap<String, GroupMember> {
        g.people()
            .map(|m| (m.name.to_lowercase(), m.clone()))
            .collect()
    };
    for group in &current.groups {
        // A group with no earlier counterpart shows up as added access in its own right.
        let Some(old) = baseline.group(&group.server, &group.group) else {
            continue;
        };
        let (had, is) = (people(old), people(group));
        // A policy can ask who is in a group that has no rights of its own.
        let on_server = |side: &Side| {
            side.servers
                .get(group.server.as_str())
                .map(Target::all_row_rules)
        };
        let policies = || rows_may_open([on_server(was)?, on_server(now)?]);
        let level = current
            .items
            .iter()
            .filter(|i| i.server == group.server && i.principal.eq_ignore_ascii_case(&group.group))
            .filter(|i| !i.denied)
            .map(|i| i.elevation)
            .max()
            .unwrap_or_default();
        let mut push = |kind, member: &GroupMember, detail: Vec<Notice>| {
            out.push(Change {
                kind,
                server: group.server.clone(),
                database: None,
                principal: member.name.clone(),
                entitlement: group.group.clone(),
                resource: None,
                except: Vec::new(),
                elevation: level,
                detail,
                item_key: None,
                expected: None,
            });
        };
        let through = |m: &GroupMember| {
            if m.path.len() > 1 {
                vec![Notice::MemberThrough {
                    path: m.path.clone(),
                }]
            } else {
                Vec::new()
            }
        };
        for (name, member) in &is {
            if had.contains_key(name) {
                continue;
            }
            // Someone an unverified list left out looks new here, which is the safe way round.
            if !old.has_gap() {
                push(ChangeKind::MemberAdded, member, through(member));
            } else {
                push(
                    ChangeKind::UnconfirmedAddition,
                    member,
                    vec![Notice::EarlierGroupUnread],
                );
            }
        }
        for (name, member) in &had {
            if is.contains_key(name) {
                continue;
            }
            if group.status == GroupStatus::Expanded {
                // The group may have held a DENY, and this person may have access from elsewhere.
                if holds_back(was, group) {
                    let mut detail = through(member);
                    detail.push(Notice::RestrictionLeft);
                    push(ChangeKind::Escalated, member, detail);
                    continue;
                }
                let lost = rights_through(was, now, group, member);
                let mut ways: Vec<String> = Vec::new();
                for right in &lost {
                    if let (Some(was), Some(is)) = (was.server(right), now.server(right)) {
                        ways.extend(still_reaches(was, is, right));
                    }
                }
                ways.sort();
                ways.dedup();
                ways.truncate(NAMED);
                let mut detail = through(member);
                if !ways.is_empty() {
                    detail.push(Notice::AccessStays { ways });
                    push(ChangeKind::AccessStays, member, detail);
                } else if let Some(reason) = may_miss_restriction(baseline, group) {
                    push(ChangeKind::UnconfirmedRemoval, member, vec![reason]);
                } else if let Some(why) = lost
                    .iter()
                    .find_map(|r| effect_unknown(was, now, r))
                    .or_else(policies)
                {
                    detail.push(why);
                    push(ChangeKind::EffectUnknown, member, detail);
                } else {
                    push(ChangeKind::MemberRemoved, member, through(member));
                }
            } else {
                push(
                    ChangeKind::UnconfirmedRemoval,
                    member,
                    vec![if group.status == GroupStatus::Unverified {
                        Notice::CurrentGroupUnverified
                    } else {
                        Notice::CurrentGroupUnread
                    }],
                );
            }
        }
    }
}

/// What the group gave this person, as if each right were their own.
fn rights_through(
    was: &Side,
    now: &Side,
    group: &GroupExpansion,
    member: &GroupMember,
) -> Vec<AccessItem> {
    let is_group = |i: &AccessItem| {
        i.principal.eq_ignore_ascii_case(&group.group)
            || i.login
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case(&group.group))
    };
    let own = |database: Option<&String>| {
        now.review.items.iter().find(|i| {
            i.kind == AssignmentKind::Account
                && i.server == group.server
                && i.database.as_ref() == database
                && i.login
                    .as_deref()
                    .unwrap_or(&i.principal)
                    .eq_ignore_ascii_case(&member.name)
        })
    };
    was.review
        .items
        .iter()
        .filter(|i| i.server == group.server && i.kind != AssignmentKind::Account && !i.denied)
        .filter(|i| is_group(i))
        .map(|right| {
            let account = own(right.database.as_ref()).or_else(|| own(None));
            let login = account.map_or(&member.name, |a| a.login.as_ref().unwrap_or(&a.principal));
            AccessItem {
                principal: member.name.clone(),
                principal_id: account
                    .map_or_else(|| member.name.clone(), |a| a.principal_id.clone()),
                principal_kind: PrincipalKind::Login,
                login: Some(login.clone()),
                flags: BTreeSet::new(),
                // The key stays the group's: the person may have a row for the same right.
                ..right.clone()
            }
        })
        .collect()
}

/// Places where row policies do not say the same in both reviews, are too many to compare or were
/// not read. Taking a policy away shows more rows, and no row of the review is gone.
fn changed_policies(baseline: &AccessReview, current: &AccessReview) -> Vec<String> {
    if baseline.is_older_format() || current.is_older_format() {
        return Vec::new();
    }
    let has_policies = |s: &ScopeStatus| {
        let server = current.servers.iter().find(|r| r.address == s.server);
        match server.and_then(|r| Family::of(r.engine)) {
            Some(Family::SqlServer | Family::Postgres) => s.database.is_some(),
            Some(Family::Oracle) => s.database.is_none(),
            Some(Family::MySql) | None => false,
        }
    };
    current
        .scopes
        .iter()
        .filter(|now| {
            has_policies(now)
                && baseline
                    .scope(&now.server, now.database.as_deref())
                    .is_some_and(|old| {
                        now.row_policies_sha256.is_none()
                            || old.row_policies_sha256 != now.row_policies_sha256
                    })
        })
        .map(place_of)
        .collect()
}

/// Places where the earlier review may have missed a restriction. If it is gone by now, there is no
/// change to report, so the place is. Limits someone accepted there do not count.
fn unknown_restrictions(was: &Side, current: &AccessReview) -> Vec<Notice> {
    let review = was.review;
    let matters = |server: &str| {
        current.servers.iter().any(|s| s.address == server)
            && was
                .servers
                .get(server)
                .is_some_and(|t| has_restrictions(t.family))
    };
    let mut places: BTreeSet<String> = review
        .scopes
        .iter()
        .filter(|s| s.state != ScopeState::Complete && matters(&s.server))
        .map(place_of)
        .collect();
    for gap in review.open_gaps() {
        let Some(server) = gap.server.as_deref().filter(|s| matters(s)) else {
            continue;
        };
        let counts = match gap.kind {
            GapKind::UnlistedRights => true,
            GapKind::UnverifiedGroups | GapKind::UnreadGroups => gap
                .group
                .as_deref()
                .and_then(|g| review.group(server, g))
                .is_some_and(|g| holds_back(was, g)),
            // Not reviewed at all, in either review.
            GapKind::SystemDatabases | GapKind::AzureServerLevel | GapKind::OtherServer => false,
        };
        if counts {
            places.insert(gap.place());
        }
    }
    places
        .into_iter()
        .map(|place| Notice::EarlierRestrictionsUnknown { place })
        .collect()
}

fn notes(was: &Side, current: &AccessReview) -> Vec<Notice> {
    let baseline = was.review;
    let mut out = Vec::new();
    if current.is_incomplete() {
        out.push(Notice::CurrentIncomplete);
    }
    if baseline.is_incomplete() {
        out.push(Notice::EarlierIncomplete);
    }
    for review in [baseline, current] {
        if review.is_older_format() {
            out.push(Notice::OlderFormat {
                name: review.name.clone(),
            });
        }
    }
    out.extend(unknown_restrictions(was, current));
    for server in &current.servers {
        let Some(old) = baseline
            .servers
            .iter()
            .find(|s| s.address == server.address)
        else {
            out.push(Notice::ServerAdded {
                server: server.address.clone(),
            });
            continue;
        };
        if let Some(other) = answers_differently(baseline, server) {
            let accepted = current.server_accepted(&other);
            out.push(other);
            out.extend(accepted);
        }
        if let (Some(was), Some(is)) = (&old.collector, &server.collector)
            && was != is
        {
            out.push(Notice::CollectorChanged {
                server: server.address.clone(),
                now: is.clone(),
                before: was.clone(),
            });
        }
    }
    let now: BTreeSet<&str> = current.servers.iter().map(|s| s.address.as_str()).collect();
    for server in &baseline.servers {
        if !now.contains(server.address.as_str()) {
            out.push(Notice::ServerMissing {
                server: server.address.clone(),
            });
        }
    }
    for group in &current.groups {
        let old = baseline.group(&group.server, &group.group);
        if group.has_gap() || old.is_some_and(GroupExpansion::has_gap) {
            out.push(Notice::GroupNotCompared {
                group: group.group.clone(),
                server: group.server.clone(),
            });
        }
        if let Some(old) = old
            && old.source != group.source
            && old.source != GroupSource::Unread
            && group.source != GroupSource::Unread
        {
            let name = group.group.clone();
            out.push(if group.source == GroupSource::ImportedFile {
                Notice::GroupNowFromFile { group: name }
            } else {
                Notice::GroupNowFromServer { group: name }
            });
        }
    }
    if baseline.finished_at_utc > current.started_at_utc {
        out.push(Notice::EarlierIsLater);
    }
    out
}
