//! Writes the statements that would carry out the revoke decisions. Text only: nothing in SQLly
//! runs this script.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

use sqlly_core::DatabaseType;

use super::allow;
use super::decisions::current_decisions;
use super::gaps::Acceptance;
use super::items::{
    DATABASE_SCOPE, Family, MYSQL_ALL, MYSQL_EVERY, MYSQL_GLOBAL, is_provider_role,
    is_shipped_principal, short_name,
};
use super::model::*;
use super::notice::Notice;
use super::restrictions::{
    Held as HeldBack, LinksCell, concerning, has_restrictions, held_by_group, is_deny_role,
    name_them, other_access, roles_from,
};
use crate::security_simulator::adapters::{mysql::sql_account, quote_ansi_ident, quote_tsql_ident};
use crate::security_simulator::{
    HypotheticalChange, NativeAction, NativeId, PrincipalKind, adapter_for,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeScript {
    pub server: String,
    pub engine: DatabaseType,
    pub text: String,
    pub statements: usize,
    /// Rows whose statement, if there is one, is a comment for a person.
    pub by_hand: usize,
}

/// What one decision needs: statements, and whatever a person has to do or know.
#[derive(Default)]
struct Step {
    run: Vec<String>,
    by_hand: Vec<String>,
    /// The statement, when only someone else can run it.
    instead: String,
    /// What running this does to other accounts, or why it will be refused.
    warnings: Vec<String>,
    /// Nothing in the review speaks against it, and it is still for a person to run.
    plain: bool,
}

impl Step {
    fn run(sql: String) -> Self {
        Self {
            run: vec![sql],
            ..Self::default()
        }
    }

    fn by_hand(why: impl Into<String>) -> Self {
        Self {
            by_hand: vec![why.into()],
            ..Self::default()
        }
    }
}

/// What a statement needs to know about its server.
pub(super) struct Target<'a> {
    pub family: Family,
    server: &'a ServerRecord,
    pub review: &'a AccessReview,
    decisions: BTreeMap<String, &'a DecisionRecord>,
    pub links: LinksCell<'a>,
    administrators: OnceCell<BTreeMap<String, Option<String>>>,
}

/// Policies that decide which rows someone sees and that may ask who is in a role.
#[derive(Default)]
pub(super) struct RowRules {
    pub policies: Vec<String>,
    /// Databases that are in the review but whose policies were not read.
    pub unread: Vec<String>,
    /// Databases of the server that are not in the review.
    pub left_out: Vec<String>,
}

impl RowRules {
    /// Why nothing can be said about what taking a role or a right away does to the rows.
    pub fn in_the_way(&self) -> Vec<String> {
        const SHOWN: usize = 5;
        let list = |names: &[String]| {
            let more = names.len().saturating_sub(SHOWN);
            let shown = names[..names.len().min(SHOWN)].join(", ");
            match more {
                0 => shown,
                n => format!("{shown} and {n} more"),
            }
        };
        let mut out = Vec::new();
        if !self.policies.is_empty() {
            out.push(format!(
                "Row security policies decide here which rows someone sees, and they can check roles and rights: {}. Someone who loses one may see more rows.",
                list(&self.policies)
            ));
        }
        if !self.unread.is_empty() {
            out.push(format!(
                "The row security policies of {} could not be read, and they can check roles and rights.",
                list(&self.unread)
            ));
        }
        if !self.left_out.is_empty() {
            out.push(format!(
                "This role counts in every database, and row security policies can check it. These were not part of the review: {}. A review of the whole server, without a choice of databases, would include them.",
                list(&self.left_out)
            ));
        }
        out
    }
}

impl<'a> Target<'a> {
    /// The server as the review found it, with nothing revoked.
    pub fn as_found(review: &'a AccessReview, server: &str) -> Option<Self> {
        let server = review.servers.iter().find(|s| s.address == server)?;
        Some(Self {
            family: Family::of(server.engine)?,
            server,
            review,
            decisions: BTreeMap::new(),
            links: LinksCell::default(),
            administrators: OnceCell::new(),
        })
    }

    /// Whether the place of this row and the server's own accounts and roles were fully read.
    pub fn is_read(&self, item: &AccessItem) -> bool {
        let whole = |database: Option<&str>| {
            self.review
                .scope(&item.server, database)
                .is_some_and(|s| s.state == ScopeState::Complete)
        };
        whole(item.database.as_deref())
            && whole(None)
            && !self.review.warnings.iter().any(|w| {
                matches!(w.message, Notice::OtherRightsUnread { .. })
                    && w.server.as_deref() == Some(item.server.as_str())
            })
    }

    /// Roles that members of this one are in, itself included, and that PostgreSQL's sign-in rules
    /// name.
    pub fn sign_in_roles(&self, item: &AccessItem) -> Vec<String> {
        let named = self.server.sign_in_roles.as_deref().unwrap_or_default();
        if named.is_empty() || item.kind != AssignmentKind::RoleMembership {
            return Vec::new();
        }
        let roles = roles_from(self, item);
        named
            .iter()
            .filter(|n| roles.iter().any(|(_, role)| role == *n))
            .cloned()
            .collect()
    }

    pub fn sign_in_rules_read(&self) -> bool {
        self.server.sign_in_roles.is_some()
    }

    /// The policies that could ask about this row.
    pub fn row_rules(&self, item: &AccessItem) -> RowRules {
        let everywhere =
            self.family == Family::Postgres && item.kind == AssignmentKind::RoleMembership;
        if everywhere {
            return self.all_row_rules();
        }
        match self.family {
            Family::MySql => RowRules::default(),
            Family::Oracle => self.row_rules_of(vec![None], false),
            Family::SqlServer | Family::Postgres => {
                self.row_rules_of(vec![item.database.clone()], false)
            }
        }
    }

    /// The policies of every database, for what counts in all of them: a PostgreSQL role, or a
    /// group someone signs in with.
    pub fn all_row_rules(&self) -> RowRules {
        // The review says when SQL Server's own databases were left out.
        let own = |db: &str| {
            self.family == Family::SqlServer
                && matches!(db, "master" | "msdb" | "model" | "tempdb")
                && self.review.scope(&self.server.address, Some(db)).is_none()
        };
        match self.family {
            Family::MySql => RowRules::default(),
            Family::Oracle => self.row_rules_of(vec![None], false),
            Family::SqlServer | Family::Postgres => {
                let seen = self.server.databases_seen.iter().filter(|db| !own(db));
                self.row_rules_of(seen.cloned().map(Some).collect(), true)
            }
        }
    }

    fn row_rules_of(&self, places: Vec<Option<String>>, everywhere: bool) -> RowRules {
        let mut rules = RowRules::default();
        if places.is_empty() {
            rules.unread.push("every database".to_string());
        }
        for place in places {
            let name = place.clone().unwrap_or_else(|| "this server".to_string());
            match self.review.scope(&self.server.address, place.as_deref()) {
                None => rules.left_out.push(name),
                Some(s) => match &s.row_policies {
                    None => rules.unread.push(name),
                    Some(found) if everywhere => rules
                        .policies
                        .extend(found.iter().map(|p| format!("{p} in {name}"))),
                    Some(found) => rules.policies.extend(found.iter().cloned()),
                },
            }
        }
        rules
    }

    /// Azure SQL Database has no `USE`; each database is its own connection.
    fn is_azure_database(&self) -> bool {
        self.server.engine == DatabaseType::AzureSqlDatabase
            || self
                .server
                .edition
                .as_deref()
                .is_some_and(|e| e.trim().eq_ignore_ascii_case("SQL Azure"))
    }

    pub fn is_revoked(&self, item: &AccessItem) -> bool {
        self.decisions
            .get(&item.key)
            .is_some_and(|d| d.decision == Decision::Revoke)
    }

    pub fn address(&self) -> &'a str {
        &self.server.address
    }

    pub fn items(&self) -> impl Iterator<Item = &'a AccessItem> + use<'a> {
        let (review, address) = (self.review, self.server.address.as_str());
        review.items.iter().filter(move |i| i.server == address)
    }

    /// Everyone who got this right from the account, or from someone who got it from them.
    pub(super) fn dependents(&self, item: &AccessItem) -> Vec<&'a AccessItem> {
        if item.denied || self.family == Family::MySql {
            return Vec::new();
        }
        let peers: Vec<&'a AccessItem> = self
            .items()
            .filter(|i| {
                i.kind == item.kind
                    && !i.denied
                    && i.key != item.key
                    && i.database == item.database
                    && i.resource_id == item.resource_id
                    && i.entitlement_id == item.entitlement_id
                    // Oracle takes a right back from every column at once.
                    && (item.columns.is_empty()
                        || i.columns == item.columns
                        || self.family == Family::Oracle)
            })
            .collect();
        let mut found: Vec<&'a AccessItem> = Vec::new();
        let mut givers = vec![grantor_name(item)];
        while let Some(giver) = givers.pop() {
            for peer in &peers {
                if peer.grantors.iter().any(|g| g == giver)
                    && !found.iter().any(|f| f.key == peer.key)
                {
                    found.push(peer);
                    givers.push(grantor_name(peer));
                }
            }
        }
        found
    }

    /// Of those, the ones nobody decided should lose it.
    fn losing_unasked(&self, item: &AccessItem) -> Vec<&AccessItem> {
        let mut found = self.dependents(item);
        found.retain(|i| !self.is_revoked(i));
        found
    }

    /// Accounts that may have got this right from the account: it can be passed on, and the review
    /// does not say who gave it to them. Oracle would take it from them without a word.
    pub(super) fn perhaps_losing(&self, item: &AccessItem) -> Vec<&AccessItem> {
        if self.family != Family::Oracle || item.denied {
            return Vec::new();
        }
        let same_right = |i: &&AccessItem| {
            i.kind == AssignmentKind::Permission
                && i.kind == item.kind
                && i.resource_id == item.resource_id
                && i.entitlement_id == item.entitlement_id
        };
        let is_own = |i: &AccessItem| i.principal_id == item.principal_id;
        if !self
            .items()
            .filter(same_right)
            .any(|i| is_own(i) && i.can_grant)
        {
            return Vec::new();
        }
        self.items()
            .filter(same_right)
            .filter(|i| !is_own(i) && i.grantors.is_empty() && !self.is_revoked(i))
            .collect()
    }

    /// Rows for single columns that a REVOKE of the same right on the whole object takes along,
    /// although nobody marked them. All four engines do this; SQL Server drops a DENY as well.
    /// Another grantor's rows survive on SQL Server and PostgreSQL.
    fn own_columns_lost(&self, item: &AccessItem) -> Vec<&'a AccessItem> {
        if item.denied || item.kind != AssignmentKind::Permission || !item.columns.is_empty() {
            return Vec::new();
        }
        let same_grantor = |i: &AccessItem| {
            i.grantors.is_empty()
                || item.grantors.is_empty()
                || i.grantors.iter().any(|g| item.grantors.contains(g))
        };
        self.items()
            .filter(|i| {
                i.kind == item.kind
                    && !i.columns.is_empty()
                    && !i.exception
                    && i.principal_id == item.principal_id
                    && i.database == item.database
                    && i.resource_id == item.resource_id
                    && i.entitlement_id == item.entitlement_id
                    && same_grantor(i)
                    && if i.denied {
                        self.family == Family::SqlServer
                    } else {
                        !self.is_revoked(i)
                    }
            })
            .collect()
    }

    /// DENYs on the same right that CASCADE may take along: the account, or someone it passed the
    /// right on to, made them, or the review does not say who did.
    fn denials_by_grantees(&self, item: &AccessItem) -> Vec<&'a AccessItem> {
        if self.family != Family::SqlServer || item.denied || !item.can_grant {
            return Vec::new();
        }
        let mut givers = BTreeSet::from([grantor_name(item)]);
        givers.extend(self.dependents(item).into_iter().map(grantor_name));
        self.items()
            .filter(|i| {
                i.denied
                    && !i.exception
                    && i.kind == item.kind
                    && i.database == item.database
                    && i.resource_id == item.resource_id
                    && i.entitlement_id == item.entitlement_id
                    && (i.grantors.is_empty()
                        || i.grantors.iter().any(|g| givers.contains(g.as_str())))
            })
            .collect()
    }

    fn describe_columns(&self, rows: &[&AccessItem]) -> String {
        let one = |i: &&AccessItem| {
            let mut out = i.describe();
            if i.can_grant {
                out.push_str(" with the right to pass it on");
            }
            if !i.grantors.is_empty() {
                out.push_str(&format!(" from {}", i.grantors.join(" and ")));
            }
            match self.decisions.get(&i.key) {
                Some(d) if d.decision == Decision::Keep => {
                    out.push_str(&format!(" (marked KEEP by {})", d.reviewer));
                }
                Some(d) => out.push_str(&format!(
                    " (marked {} by {})",
                    d.decision.code(),
                    d.reviewer
                )),
                None => out.push_str(" (not decided)"),
            }
            out
        };
        rows.iter().map(one).collect::<Vec<_>>().join(", ")
    }

    /// `BOB (marked keep by Lee), CID (not decided)`, those to keep first.
    fn name_them(&self, items: &[&AccessItem]) -> String {
        let mut names: Vec<(u8, String)> = items
            .iter()
            .map(|i| match self.decisions.get(&i.key) {
                Some(d) if d.decision == Decision::Keep => (
                    0,
                    format!("{} (marked KEEP by {})", i.principal, d.reviewer),
                ),
                Some(d) => (
                    1,
                    format!(
                        "{} (marked {} by {})",
                        i.principal,
                        d.decision.code(),
                        d.reviewer
                    ),
                ),
                None => (2, format!("{} (not decided)", i.principal)),
            })
            .collect();
        names.sort();
        let names: Vec<String> = names.into_iter().map(|(_, n)| n).collect();
        names.join(", ")
    }

    fn is_mariadb(&self) -> bool {
        self.server.engine == DatabaseType::MariaDb
            || self
                .server
                .version
                .as_deref()
                .is_some_and(|v| v.to_lowercase().contains("mariadb"))
    }

    /// `(8, 4)` for `8.4.11`.
    fn version(&self) -> Option<(u32, u32)> {
        let mut parts = self
            .server
            .version
            .as_deref()?
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|p| p.parse::<u32>().ok());
        Some((parts.next()?, parts.next().unwrap_or(0)))
    }

    /// PostgreSQL 16 began keeping one membership for each grantor.
    fn keeps_membership_grantors(&self) -> bool {
        self.server.version.as_deref().is_some_and(|v| {
            v.split(|c: char| !c.is_ascii_digit())
                .find(|part| !part.is_empty())
                .and_then(|major| major.parse::<u32>().ok())
                // `server_version_num` is 160004 for 16.4.
                .is_some_and(|n| if n >= 10_000 { n >= 160_000 } else { n >= 16 })
        })
    }
}

/// How other rows name this account when it is the one who granted them something.
pub(super) fn grantor_name(item: &AccessItem) -> &str {
    let id = item.principal_id.as_str();
    id.strip_prefix("server:").unwrap_or(id)
}

/// One script per server that has something marked for revoking.
pub fn build_revoke_script(review: &AccessReview) -> Vec<RevokeScript> {
    revoke_script(review, allow::STEPS_RUN)
}

/// `steps_run` is [`allow::STEPS_RUN`]. The tests of the list turn it on.
pub(super) fn revoke_script(review: &AccessReview, steps_run: bool) -> Vec<RevokeScript> {
    let review = &with_logins(review);
    let decisions = current_decisions(review);
    let mut by_server: BTreeMap<&str, Vec<(&AccessItem, &DecisionRecord)>> = BTreeMap::new();
    for item in &review.items {
        if let Some(record) = decisions.get(&item.key)
            && record.decision == Decision::Revoke
        {
            by_server
                .entry(&item.server)
                .or_default()
                .push((item, record));
        }
    }
    let mut scripts = Vec::new();
    for server in &review.servers {
        let Some(mut rows) = by_server.remove(server.address.as_str()) else {
            continue;
        };
        let Some(family) = Family::of(server.engine) else {
            continue;
        };
        let target = Target {
            family,
            server,
            review,
            decisions: decisions.clone(),
            links: LinksCell::default(),
            administrators: OnceCell::new(),
        };
        let order = revoke_order(&rows);
        let own = collector_rows(&target, &rows);
        rows.sort_by_cached_key(|(i, _)| {
            (
                own.contains(i.key.as_str()),
                i.database.clone(),
                // MySQL refuses to revoke a column right that went with the right on the table.
                i.columns.is_empty(),
                order.get(i.key.as_str()).copied(),
                i.principal.clone(),
            )
        });
        let passes_on = grant_options(family, &rows, review);
        let mut text = header(review, server, steps_run)
            + &administrators(&target, &rows)
            + &indirect_control(&target);
        let (mut statements, mut by_hand) = (0, 0);
        let mut parts: Vec<(&AccessItem, &DecisionRecord, Step)> = rows
            .into_iter()
            .map(|(item, record)| {
                let mut step = plain_step(&target, item);
                if passes_on.contains(item.key.as_str()) && step.by_hand.is_empty() {
                    step.run.extend(revoke_grant_option(&target, item));
                }
                (item, record, guard(&target, item, step, steps_run))
            })
            .collect();
        // The order above stays as it is within each group.
        parts.sort_by_key(|(i, _, step)| (own.contains(i.key.as_str()), step.plain));
        let mut section: Option<(bool, bool, &Option<String>)> = None;
        for (item, record, step) in parts {
            let is_own = own.contains(item.key.as_str());
            if is_own && section.is_none_or(|(own, _, _)| !own) {
                text.push_str(&format!(
                    "\n-- ===== LAST: access of the account that collected this review ({}) =====\n-- Run everything above first. Then run this part signed in as a DIFFERENT administrator, and\n-- check that this administrator can still sign in and manage the server afterwards.\n",
                    comment(server.collector.as_deref().unwrap_or_default())
                ));
            }
            if !steps_run
                && section.is_none_or(|(own, plain, _)| (own, plain) != (is_own, step.plain))
            {
                text.push_str(if step.plain {
                    NOTHING_AGAINST
                } else {
                    WITH_REASON
                });
            }
            if section != Some((is_own, step.plain, &item.database)) {
                section = Some((is_own, step.plain, &item.database));
                text.push_str(&enter(&target, item.database.as_deref(), steps_run));
            }
            text.push_str(&format!(
                "\n-- {}: {}\n-- Decided by {} at {}{}\n",
                comment(&item.principal),
                comment(&item.describe()),
                comment(&record.reviewer),
                comment(&record.decided_at_utc),
                if record.note.is_empty() {
                    String::new()
                } else {
                    format!(". Note: {}", comment(&record.note))
                }
            ));
            for (certain, left) in still_has(&target, item) {
                let label = if certain {
                    "STILL HAS ACCESS"
                } else {
                    "MAY STILL HAVE ACCESS"
                };
                text.push_str(&format!("-- {label}: {}\n", comment(&left)));
            }
            for warning in step.warnings {
                text.push_str(&format!("-- WARNING: {}\n", comment(&warning)));
            }
            statements += step.run.len();
            for sql in step.run {
                text.push_str(&sql);
                text.push('\n');
            }
            if !step.by_hand.is_empty() {
                by_hand += 1;
                for why in step.by_hand {
                    text.push_str(&format!("-- BY HAND: {}\n", comment(&why)));
                }
            }
        }
        scripts.push(RevokeScript {
            server: server.address.clone(),
            engine: server.engine,
            text,
            statements,
            by_hand,
        });
    }
    scripts
}

const WITH_REASON: &str = "\n-- ===== THE REVIEW GIVES A REASON TO BE CAREFUL WITH THESE =====\n";
const NOTHING_AGAINST: &str = "\n-- ===== Nothing in this review speaks against these, but SQLly doesn't check everything =====\n";

fn header(review: &AccessReview, server: &ServerRecord, steps_run: bool) -> String {
    let runs = if steps_run {
        "-- A statement stands on a line of its own only when it is of a simple kind and nothing in the\n-- review speaks against it. Every other one is in a comment that starts with BY HAND, with the reason.\n"
    } else {
        "-- SQLly writes the statements, a person checks and runs them. Every statement here is a comment that\n-- starts with BY HAND, so running this file as it is changes nothing. Those with a reason to be\n-- careful come first.\n"
    };
    format!(
        "-- Revoke script for {} ({})\n-- From access review \"{}\", collected {}\n-- Review content SHA-256: {}\n-- SQLly wrote this script and has not run any of it. Read every statement, try it on a test\n-- server first, and run it yourself under your change process.\n-- Access may have changed since the review was collected.\n-- Only the rows marked for revoking are taken away. Access through a role, a group, PUBLIC or a wider\n-- grant stays. STILL HAS ACCESS and MAY STILL HAVE ACCESS name what the review shows of it. That list\n-- may be incomplete, so check what the account can still do after the revoke.\n-- Views, procedures, triggers and applications can check who is in a role or holds a right. SQLly\n-- does not read that code, so a step may change more than this script says.\n{runs}",
        comment(&server.address),
        comment(
            server
                .reported_name
                .as_deref()
                .unwrap_or("name not reported")
        ),
        comment(&review.name),
        comment(&review.finished_at_utc),
        comment(&review.content_sha256),
    ) + unread_sign_in_rules(server)
        + &accepted(review)
        + incomplete(review)
        + &open_sessions(server.engine)
}

fn unread_sign_in_rules(server: &ServerRecord) -> &'static str {
    if Family::of(server.engine) == Some(Family::Postgres) && server.sign_in_roles.is_none() {
        "-- NOT CHECKED: the sign-in rules in pg_hba.conf were not read. They can turn away the members of a\n-- role, so someone who leaves that role may be able to sign in.\n"
    } else {
        ""
    }
}

fn accepted(review: &AccessReview) -> String {
    let lines: Vec<String> = review.acceptances.iter().map(Acceptance::line).collect();
    if lines.is_empty() {
        return String::new();
    }
    format!("-- LIMITS ACCEPTED: {}\n", comment(&lines.join(" | ")))
}

fn incomplete(review: &AccessReview) -> &'static str {
    if review.is_incomplete() {
        "-- INCOMPLETE REVIEW: something could not be read, so there may be access and accounts that this\n-- script does not know about. The report lists what is missing.\n"
    } else {
        ""
    }
}

impl Target<'_> {
    fn full_control(&self) -> &BTreeMap<String, Option<String>> {
        self.administrators.get_or_init(|| full_control(self))
    }
}

/// Everyone who may do anything on the server, by lower-case name, with the role or group that
/// gives it to them when they do not hold it themselves.
fn full_control(target: &Target) -> BTreeMap<String, Option<String>> {
    const FULL: [&str; 10] = [
        "sysadmin",
        "CONTROL SERVER",
        "SUPERUSER",
        "rds_superuser",
        "cloudsqlsuperuser",
        "azure_pg_admin",
        "neon_superuser",
        "SUPER",
        "DBA",
        "SYSDBA",
    ];
    // An Azure SQL database is all there is to its connection: its owner has full control of it.
    let azure = target.is_azure_database();
    let server_wide: Vec<&AccessItem> = target
        .items()
        .filter(|i| (azure || i.database.is_none()) && !i.denied)
        .collect();
    let owns_azure = |i: &AccessItem| {
        azure
            && (i.kind == AssignmentKind::RoleMembership && i.entitlement_id == "db_owner"
                || i.entitlement_id == "CONTROL"
                    && i.resource_id.as_deref() == Some("database:current"))
    };
    let mut found: BTreeMap<String, Option<String>> = server_wide
        .iter()
        .filter(|i| FULL.contains(&i.entitlement.as_str()) || is_mysql_all(i) || owns_azure(i))
        .map(|i| (i.principal.to_lowercase(), None))
        .collect();
    let mut links: Vec<(String, &String)> = server_wide
        .iter()
        .filter(|i| i.kind == AssignmentKind::RoleMembership)
        .map(|i| (i.principal.to_lowercase(), &i.entitlement))
        .collect();
    for group in &target.review.groups {
        if group.server == target.server.address {
            let members = group.members.iter().map(|m| m.name.to_lowercase());
            links.extend(members.map(|m| (m, &group.group)));
        }
    }
    loop {
        let before = found.len();
        for (member, of) in &links {
            if !found.contains_key(member) && found.contains_key(&of.to_lowercase()) {
                found.insert(member.clone(), Some((*of).clone()));
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

/// Whether a row belongs to an account the server came with, or to one that may do anything there:
/// `Some(None)` by itself, `Some(Some(via))` through a role or group.
fn administrator(
    target: &Target,
    full: &BTreeMap<String, Option<String>>,
    item: &AccessItem,
) -> Option<Option<String>> {
    let name = item.principal.to_lowercase();
    let came_with_it = match target.family {
        Family::SqlServer => name == "sa",
        Family::Postgres => name == "postgres",
        Family::MySql => name.starts_with("'root'@"),
        Family::Oracle => matches!(name.as_str(), "sys" | "system"),
    };
    if came_with_it || item.has_flag(AccountFlag::System) {
        return Some(None);
    }
    let login = item.login.as_ref().map(|l| l.to_lowercase());
    full.get(&name)
        .or_else(|| login.and_then(|l| full.get(&l)))
        .cloned()
}

/// Whether this account came with the server or may do anything there.
pub(super) fn is_administrator(target: &Target, item: &AccessItem) -> bool {
    administrator(target, target.full_control(), item).is_some()
}

fn is_mysql_all(item: &AccessItem) -> bool {
    item.entitlement_id == MYSQL_ALL && item.resource_id.as_deref() == Some(MYSQL_GLOBAL)
}

/// Marking one of these is easily done by mistake and can lock everybody out.
fn administrators(target: &Target, rows: &[(&AccessItem, &DecisionRecord)]) -> String {
    const SHOWN: usize = 5;
    let full = target.full_control();
    let unread: Vec<String> = target
        .review
        .groups
        .iter()
        .filter(|g| g.server == target.server.address && g.status != GroupStatus::Expanded)
        .filter(|g| full.contains_key(&g.group.to_lowercase()))
        .map(|g| comment(&g.group))
        .collect();
    let unread = if unread.is_empty() {
        String::new()
    } else {
        format!(
            "-- WARNING: every member of {} is an administrator, and SQLly could not confirm who all of them\n-- are. An account in this script may be one of them without being listed as an administrator.\n",
            unread.join(", ")
        )
    };
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (item, _) in rows {
        if let Some(via) = administrator(target, full, item) {
            let through = via.map(|v| format!(" (through {v})")).unwrap_or_default();
            found
                .entry(format!("{}{through}", item.principal))
                .or_default()
                .push(item.describe());
        }
    }
    if found.is_empty() {
        return unread;
    }
    let mut out = String::from(
        "-- WARNING: this script takes access from built-in or administrator accounts:\n",
    );
    for (name, rights) in found {
        let more = match rights.len().saturating_sub(SHOWN) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        let shown = rights[..rights.len().min(SHOWN)].join(", ");
        out.push_str(&format!(
            "--   {}: {}{more}\n",
            comment(&name),
            comment(&shown)
        ));
    }
    out + "-- Backups, scheduled jobs and tools may sign in as them, and without an administrator nobody can\n-- manage the server. Before running this, check that nothing depends on them and that another\n-- administrator can sign in. If one was marked by mistake, take its part out.\n"
        + &unread
}

/// What the administrator warning leaves out. Always written: no warning is not "no administrators".
fn indirect_control(target: &Target) -> String {
    let version = target.version();
    let since = |major: u32, minor: u32| version.map(|v| v >= (major, minor));
    let examples = match target.family {
        Family::SqlServer if target.is_azure_database() => "IMPERSONATE on dbo",
        Family::SqlServer => {
            "membership of securityadmin, or IMPERSONATE on an administrator's login"
        }
        Family::Postgres => match since(11, 0) {
            Some(false) => "",
            _ => {
                "membership of pg_execute_server_program, pg_write_server_files or pg_read_server_files"
            }
        },
        Family::MySql if target.is_mariadb() => {
            "CREATE USER, SET USER, or write access to the mysql database"
        }
        Family::MySql => match (since(8, 2), since(8, 0)) {
            (Some(true), _) => {
                "CREATE USER, SET_ANY_DEFINER, or write access to the mysql database"
            }
            (_, Some(true)) => "CREATE USER, SET_USER_ID, or write access to the mysql database",
            (_, Some(false)) => "CREATE USER, or write access to the mysql database",
            _ => {
                "CREATE USER, SET_ANY_DEFINER (SET_USER_ID before MySQL 8.2), or write access to the mysql database"
            }
        },
        Family::Oracle => "GRANT ANY ROLE, GRANT ANY PRIVILEGE, ALTER USER or BECOME USER",
    };
    let examples = if examples.is_empty() {
        String::new()
    } else {
        format!(", such as {examples}")
    };
    format!(
        "-- NOT CHECKED: rights that can lead to full control indirectly{examples}.\n-- An account in this script may hold one without a warning here.\n"
    )
}

/// Taking access away does not disconnect anyone.
fn open_sessions(engine: DatabaseType) -> String {
    let query = match Family::of(engine) {
        Some(Family::SqlServer) => {
            "SELECT session_id, login_name, login_time, host_name, program_name FROM sys.dm_exec_sessions WHERE is_user_process = 1"
        }
        Some(Family::Postgres) => {
            "SELECT pid, usename, datname, backend_start, application_name FROM pg_stat_activity WHERE usename IS NOT NULL"
        }
        Some(Family::MySql) => {
            "SELECT ID, USER, HOST, DB, TIME FROM information_schema.PROCESSLIST"
        }
        Some(Family::Oracle) => {
            "SELECT SID, SERIAL#, USERNAME, LOGON_TIME, PROGRAM FROM V$SESSION WHERE USERNAME IS NOT NULL"
        }
        None => return String::new(),
    };
    format!(
        "-- Disabling or locking an account does not end the sessions it has open. Look for them with:\n--   {query};\n"
    )
}

/// Rows the collecting account's own access hangs on: its own, those of its login, of the roles
/// and groups it is in, and of whoever gave it something listed here.
fn collector_rows<'a>(
    target: &Target,
    rows: &[(&'a AccessItem, &DecisionRecord)],
) -> BTreeSet<&'a str> {
    let Some(collector) = target.server.collector.as_deref() else {
        return BTreeSet::new();
    };
    let is_collector = |i: &AccessItem| {
        same_account(collector, &i.principal)
            || i.login
                .as_deref()
                .is_some_and(|l| same_account(collector, l))
            || target
                .review
                .group(&i.server, &i.principal)
                .is_some_and(|g| g.members.iter().any(|m| same_account(collector, &m.name)))
    };
    let memberships: Vec<&AccessItem> = target
        .items()
        .filter(|i| i.kind == AssignmentKind::RoleMembership)
        .collect();
    let mut mine: BTreeSet<(Option<&str>, &str)> = target
        .items()
        .filter(|i| is_collector(i))
        .map(|i| (i.database.as_deref(), i.principal_id.as_str()))
        .collect();
    loop {
        let more: Vec<_> = memberships
            .iter()
            .map(|m| (m, (m.database.as_deref(), m.principal_id.as_str())))
            .filter(|(_, member)| mine.contains(member))
            .map(|(m, _)| (m.database.as_deref(), m.entitlement_id.as_str()))
            .filter(|role| !mine.contains(role))
            .collect();
        if more.is_empty() {
            break;
        }
        mine.extend(more);
    }
    rows.iter()
        .filter(|(i, _)| {
            let holds = |i: &AccessItem| {
                mine.contains(&(i.database.as_deref(), i.principal_id.as_str()))
                    // A PostgreSQL role is one account in every database.
                    || i.database.is_some()
                        && target.family == Family::Postgres
                        && mine.contains(&(None, i.principal_id.as_str()))
            };
            holds(i) || target.dependents(i).into_iter().any(holds)
        })
        .map(|(i, _)| i.key.as_str())
        .collect()
}

/// Names and notes come from other people: a line break would end the comment and turn the rest
/// into a statement.
fn comment(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{85}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn enter(target: &Target, database: Option<&str>, steps_run: bool) -> String {
    let mark = if steps_run { "" } else { "-- " };
    let title = match database {
        Some(db) => format!("\n-- ===== Database {} =====\n", comment(db)),
        None => "\n-- ===== Server-wide =====\n".to_string(),
    };
    let connect = |db: &str| format!("-- Connect to {} before running this part.\n", comment(db));
    let how = match (target.family, database) {
        (Family::SqlServer, db) => {
            let db = db.unwrap_or("master");
            match quote_tsql_ident(db) {
                Ok(name) if !target.is_azure_database() => {
                    format!("{mark}USE {};\n", comment(&name))
                }
                _ => connect(db),
            }
        }
        (_, None) => String::new(),
        (_, Some(db)) => connect(db),
    };
    title + &how
}

/// Whether someone other than the owner made one of the grants behind this row.
pub(super) fn other_grantors(item: &AccessItem) -> impl Iterator<Item = &String> {
    item.grantors
        .iter()
        .filter(|g| item.resource_owner.as_ref() != Some(*g))
}

/// Whoever granted this and does not own the object.
pub(super) fn oracle_grantors(item: &AccessItem) -> Vec<String> {
    let owner = item
        .resource_id
        .as_deref()
        .and_then(|r| r.split_once('.'))
        .map(|(owner, _)| owner);
    item.grantors
        .iter()
        .filter(|g| owner.is_some_and(|o| o != g.as_str()))
        .cloned()
        .collect()
}

/// A grantor can only take back what they gave while they still hold the right themselves, so
/// their own rights go last. Rows that name a grantor come first, furthest from the owner first.
fn revoke_order(rows: &[(&AccessItem, &DecisionRecord)]) -> BTreeMap<String, (bool, usize)> {
    type Right<'a> = (&'a Option<String>, &'a Option<String>, &'a str);
    let mut grants: BTreeMap<Right<'_>, Vec<&AccessItem>> = BTreeMap::new();
    for (i, _) in rows {
        if matches!(
            i.kind,
            AssignmentKind::Permission | AssignmentKind::RoleMembership
        ) {
            grants
                .entry((&i.database, &i.resource_id, i.entitlement_id.as_str()))
                .or_default()
                .push(i);
        }
    }
    let mut order = BTreeMap::new();
    for (item, _) in rows {
        let peers = grants
            .get(&(
                &item.database,
                &item.resource_id,
                item.entitlement_id.as_str(),
            ))
            .map_or(&[][..], Vec::as_slice);
        // How many steps of passing on lie below this account. Grants cannot form a circle, but a
        // review file could say so; no chain is longer than the list.
        let mut depth = 0;
        let mut level: BTreeSet<&str> = [grantor_name(item)].into();
        while depth < peers.len() {
            level = peers
                .iter()
                .filter(|p| p.grantors.iter().any(|g| level.contains(g.as_str())))
                .map(|p| grantor_name(p))
                .collect();
            if level.is_empty() {
                break;
            }
            depth += 1;
        }
        let first = item.kind == AssignmentKind::Permission && other_grantors(item).count() > 0;
        order.insert(item.key.clone(), (!first, depth));
    }
    order
}

/// MySQL keeps the right to pass rights on apart from the rights: it outlives them. For each
/// account and resource that loses everything, the last row takes that away too.
fn grant_options<'a>(
    family: Family,
    rows: &[(&'a AccessItem, &DecisionRecord)],
    review: &AccessReview,
) -> BTreeSet<&'a str> {
    if family != Family::MySql {
        return BTreeSet::new();
    }
    let place = |i: &AccessItem| {
        (
            i.server.clone(),
            i.principal_id.clone(),
            i.resource_id.clone(),
        )
    };
    let revoked: BTreeSet<&str> = rows.iter().map(|(i, _)| i.key.as_str()).collect();
    let is_right = |i: &AccessItem| i.kind == AssignmentKind::Permission && !i.denied;
    let kept: BTreeSet<_> = review
        .items
        .iter()
        .filter(|i| is_right(i) && !revoked.contains(i.key.as_str()))
        .map(place)
        .collect();
    let mut last = BTreeMap::new();
    let mut passes_on = BTreeSet::new();
    let mut listed = BTreeSet::new();
    for (i, _) in rows.iter().filter(|(i, _)| is_right(i)) {
        let place = place(i);
        if i.can_grant {
            passes_on.insert(place.clone());
        }
        if i.entitlement_id == "GRANT OPTION" {
            listed.insert(place.clone());
        }
        last.insert(place, i.key.as_str());
    }
    last.into_iter()
        .filter(|(p, _)| passes_on.contains(p) && !kept.contains(p) && !listed.contains(p))
        .map(|(_, key)| key)
        .collect()
}

fn revoke_grant_option(target: &Target, item: &AccessItem) -> Vec<String> {
    let change = HypotheticalChange::RevokePrivilege {
        subject: NativeId::new(&item.principal_id),
        resource: NativeId::new(item.resource_id.clone().unwrap_or_default()),
        action: NativeAction::new("GRANT OPTION"),
        columns: Vec::new(),
    };
    adapter_for(target.server.engine)
        .render_change(&change)
        .map(|script| script.forward_sql)
        .unwrap_or_default()
}

/// The revoke on its own, whatever else it would do.
fn plain_step<'a>(target: &Target<'a>, item: &'a AccessItem) -> Step {
    let family = target.family;
    if item.exception {
        return Step::by_hand(
            "This row is a column taken out of a grant. Removing it would widen access, so no statement was written: the account's right on the table would then include the column. It goes with the grant on the table.",
        );
    }
    if item.denied || is_deny_role(family, item) {
        let (what, how) = if item.denied {
            ("This row is a DENY.", "Removing")
        } else {
            ("This role only takes access away.", "Leaving")
        };
        return Step::by_hand(format!(
            "{what} {how} it would widen access, so no statement was written. {}",
            other_access(target, item, &[], &[item]),
        ));
    }
    if family == Family::SqlServer && item.principal.eq_ignore_ascii_case("dbo") {
        return Step::by_hand("dbo cannot lose rights; change who owns the database.");
    }
    if is_ambiguous(family, item) {
        return Step::by_hand(format!(
            "The name {} reads like another account's id, so a statement could hit the wrong one.",
            item.principal
        ));
    }
    match item.kind {
        AssignmentKind::Account => {
            let mut step = account(target, item);
            step.by_hand.extend(still_connects(target, item));
            step
        }
        AssignmentKind::Ownership => {
            Step::by_hand("Ownership has to be given to someone else. Choose the new owner first.")
        }
        AssignmentKind::Attribute => attribute(item),
        AssignmentKind::RoleMembership => {
            let mut step = membership(target, item);
            // Earlier versions keep one membership and ask nobody.
            if target.family == Family::Postgres && target.keeps_membership_grantors() {
                step.warnings.extend(refused(target, item));
            }
            step
        }
        AssignmentKind::Permission => permission(target, item),
    }
}

/// See [`Notice::AmbiguousName`](super::notice::Notice::AmbiguousName).
fn is_ambiguous(family: Family, item: &AccessItem) -> bool {
    match family {
        Family::SqlServer => {
            item.principal_id.starts_with("server:") && item.principal_id == item.principal
        }
        Family::Postgres => {
            item.principal_id.eq_ignore_ascii_case("public") && !item.has_flag(AccountFlag::Public)
        }
        Family::MySql | Family::Oracle => false,
    }
}

fn attribute(item: &AccessItem) -> Step {
    const KNOWN: [&str; 5] = [
        "SUPERUSER",
        "CREATEROLE",
        "CREATEDB",
        "REPLICATION",
        "BYPASSRLS",
    ];
    if !KNOWN.contains(&item.entitlement_id.as_str()) {
        return Step::by_hand(format!("Unknown role attribute {}.", item.entitlement_id));
    }
    match quote_ansi_ident(&item.principal_id) {
        Ok(role) => Step::run(format!("ALTER ROLE {role} NO{};", item.entitlement_id)),
        Err(e) => Step::by_hand(e.to_string()),
    }
}

fn membership(target: &Target, item: &AccessItem) -> Step {
    if target.family == Family::Postgres
        && target.keeps_membership_grantors()
        && !item.grantors.is_empty()
    {
        let quoted = (
            quote_ansi_ident(&item.entitlement_id),
            quote_ansi_ident(&item.principal_id),
        );
        let (Ok(role), Ok(member)) = quoted else {
            return Step::by_hand("The role name cannot be quoted.");
        };
        let mut step = Step::default();
        for grantor in &item.grantors {
            match quote_ansi_ident(grantor) {
                Ok(by) => step
                    .run
                    .push(format!("REVOKE {role} FROM {member} GRANTED BY {by};")),
                Err(e) => step.by_hand.push(e.to_string()),
            }
        }
        return step;
    }
    render(
        target,
        &HypotheticalChange::RemoveRoleMember {
            member: principal(target.family, item),
            role: exact(target.family, &item.entitlement_id),
        },
    )
}

fn permission(target: &Target, item: &AccessItem) -> Step {
    let family = target.family;
    let resource = item.resource_id.clone().unwrap_or_default();
    if resource.starts_with("other:") {
        return Step::by_hand(format!(
            "Write the REVOKE for {} by hand; SQLly does not script this kind of object.",
            item.describe()
        ));
    }
    let base = if let Some(db) = resource.strip_prefix("database:")
        && family == Family::Postgres
    {
        postgres_database(item, db)
    } else {
        let Some(resource) = exact_resource(family, &resource) else {
            return Step::by_hand(format!(
                "{} has a dot inside one of its names, so SQLly cannot tell where the name splits. Write this REVOKE by hand.",
                item.resource.as_deref().unwrap_or(&resource)
            ));
        };
        render(
            target,
            &HypotheticalChange::RevokePrivilege {
                subject: principal(family, item),
                resource: NativeId::new(resource),
                action: NativeAction::new(&item.entitlement_id),
                // Oracle revokes a right from every column at once.
                columns: if family == Family::Oracle {
                    Vec::new()
                } else {
                    item.columns.clone()
                },
            },
        )
    };
    by_grantor(target, item, base)
}

/// Lets a statement run by itself only when [`allow`] has its form on the list, and nothing the
/// review shows holds back the accounts it concerns, anywhere it could reach. This does not depend
/// on what the other steps do, so it holds for any part of the script, in any order. Otherwise a
/// person gets the statement, with every reason. Every statement in the script passes here.
fn guard<'a>(target: &Target<'a>, item: &'a AccessItem, mut step: Step, steps_run: bool) -> Step {
    let sql = if step.run.is_empty() {
        step.instead.clone()
    } else {
        step.run.join(" ")
    };
    let then_run = if sql.is_empty() {
        ".".to_string()
    } else {
        format!(", then run: {sql}")
    };
    let mut why = Vec::new();
    let lost = target.own_columns_lost(item);
    if !lost.is_empty() {
        why.push(columns_lost(target, &lost, &sql));
    }
    if closes_a_column(target, item) {
        why.push(format!(
            "{} keeps {} on {}, and SQL Server then leaves {} out of that right, for everyone who has it from there. If that is what you want, run: {sql}",
            item.principal,
            item.entitlement,
            item.resource.as_deref().unwrap_or("the table"),
            item.columns.join(", "),
        ));
    }
    if changes_grants(target.family, item) {
        let HeldBack {
            mut restrictions,
            built_in,
            rivals,
        } = concerning(target, item);
        let passed_on = target.denials_by_grantees(item);
        for denied in passed_on.iter().copied() {
            if !restrictions.iter().any(|r| r.key == denied.key) {
                restrictions.push(denied);
            }
        }
        let engine = target.server.engine.display_name();
        if !restrictions.is_empty() || !built_in.is_empty() {
            why.push(format!(
                "{engine} holds accounts back here, and this step may end that: {}. {} SQLly does not work out what would open. Check that, revoke or DENY what should stay closed{then_run}",
                name_them(&restrictions, &built_in),
                other_access(target, item, &passed_on, &restrictions),
            ));
        }
        if !rivals.is_empty() {
            why.push(format!(
                "Of several grants that match a database or table, {engine} uses only one, and which one is not always clear. Without this one, another may start to apply and give more: {}. Check what those give{then_run}",
                name_them(&rivals, &[]),
            ));
        }
    }
    if !step.run.is_empty() {
        let reasons = allow::reasons(target, item, &step.run);
        if !steps_run && reasons.is_empty() && why.is_empty() {
            step.run.clear();
            step.plain = step.by_hand.is_empty() && step.warnings.is_empty();
            step.by_hand.push(if step.plain {
                sql
            } else {
                format!("If it is right, run: {sql}")
            });
            return step;
        }
        if !reasons.is_empty() {
            // A line above may have given the statement already.
            let end = if why.is_empty() {
                format!(" If it is right, run: {sql}")
            } else {
                String::new()
            };
            why.push(format!("{}{end}", reasons.join(" ")));
        }
    }
    if !why.is_empty() {
        step.run.clear();
        step.by_hand.splice(0..0, why);
    }
    step
}

/// Whether carrying this out takes a grant or a membership away. Switching an account off leaves
/// all its rows, and what holds it back, as they are.
fn changes_grants(family: Family, item: &AccessItem) -> bool {
    has_restrictions(family)
        && !item.denied
        && !is_deny_role(family, item)
        && match item.kind {
            AssignmentKind::RoleMembership | AssignmentKind::Permission => true,
            AssignmentKind::Account | AssignmentKind::Ownership | AssignmentKind::Attribute => {
                false
            }
        }
}

/// Granting them again is not scripted: the grantor may have to do it, and until then the account
/// has lost them.
fn columns_lost(target: &Target, lost: &[&AccessItem], sql: &str) -> String {
    let mut why = format!(
        "{} takes this account's rows for single columns together with this right, and they are not marked for revoking: {}. Either mark them as well, or run the REVOKE and then grant them again exactly as they were: {sql}",
        target.server.engine.display_name(),
        target.describe_columns(lost),
    );
    if lost.iter().any(|i| i.denied) {
        why.push_str(" Put a lost DENY back at once: without it, a role or group can give the account that column.");
    }
    why
}

/// Whether SQL Server turns this revoke of a column into a gap in the same right on the table,
/// which stays: both came from the same grantor.
fn closes_a_column(target: &Target, item: &AccessItem) -> bool {
    target.family == Family::SqlServer
        && item.kind == AssignmentKind::Permission
        && !item.denied
        && !item.columns.is_empty()
        && target.items().any(|r| {
            r.kind == item.kind
                && r.database == item.database
                && r.resource_id == item.resource_id
                && r.entitlement_id == item.entitlement_id
                && r.principal_id == item.principal_id
                && r.columns.is_empty()
                && !r.denied
                && !target.is_revoked(r)
                && (r.grantors.is_empty()
                    || item.grantors.is_empty()
                    || r.grantors.iter().any(|g| item.grantors.contains(g)))
        })
}

/// Why a REVOKE that would reach further than the decisions do is written to be refused.
fn refused(target: &Target, item: &AccessItem) -> Vec<String> {
    let losing = target.losing_unasked(item);
    if losing.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "{who} passed this on to accounts that are not marked for revoking: {}. The REVOKE below has no CASCADE, so {} refuses it and nothing changes. Either have someone else grant it to them first, or mark them as well, or add CASCADE to take it from all of them.",
        target.name_them(&losing),
        target.server.engine.display_name(),
        who = item.principal,
    )]
}

/// SQL Server refuses to revoke a right that may be passed on unless the statement says CASCADE.
/// It is added only when the review shows that nobody else loses anything by it.
fn sql_server_cascade(target: &Target, item: &AccessItem) -> (bool, Vec<String>) {
    if !item.can_grant {
        return (false, Vec::new());
    }
    let refused = refused(target, item);
    if !refused.is_empty() {
        return (false, refused);
    }
    let who = &item.principal;
    if !target.is_read(item) {
        return (
            false,
            vec![format!(
                "{who} may pass this right on, and this place was not fully read, so there may be accounts that got it from {who}. The REVOKE below has no CASCADE, so SQL Server refuses it (error 4611) and nothing changes. Find those accounts first, then add CASCADE."
            )],
        );
    }
    (
        true,
        vec![format!(
            "{who} may pass this right on, so SQL Server requires CASCADE. The review found nobody else who would lose it. Check again before running: anyone {who} gave it to since then loses it too, and CASCADE also takes back every DENY that {who} made with it."
        )],
    )
}

/// One statement for each grantor. A plain REVOKE takes back only one of the grants and leaves
/// the access in place without an error.
fn by_grantor(target: &Target, item: &AccessItem, base: Step) -> Step {
    let [sql] = base.run.as_slice() else {
        return base;
    };
    // The adapters write CASCADE for a person who has seen what it does. Nobody has here.
    let sql = &format!(
        "{};",
        sql.trim_end_matches(';').trim_end_matches(" CASCADE")
    );
    let family = target.family;
    let mut step = Step {
        by_hand: base.by_hand.clone(),
        warnings: base.warnings.clone(),
        ..Step::default()
    };
    let mut cascade = "";
    match family {
        Family::SqlServer => {
            let (needed, warnings) = sql_server_cascade(target, item);
            cascade = if needed { " CASCADE" } else { "" };
            step.warnings.extend(warnings);
        }
        Family::Postgres => step.warnings.extend(refused(target, item)),
        Family::MySql | Family::Oracle => {}
    }
    match family {
        Family::SqlServer if !item.grantors.is_empty() => {
            for grantor in &item.grantors {
                match quote_tsql_ident(grantor) {
                    Ok(by) => step
                        .run
                        .push(format!("{}{cascade} AS {by};", sql.trim_end_matches(';'))),
                    Err(e) => step.by_hand.push(e.to_string()),
                }
            }
        }
        Family::Postgres if other_grantors(item).count() > 0 => {
            for grantor in other_grantors(item) {
                match quote_ansi_ident(grantor) {
                    // PostgreSQL ignores GRANTED BY for objects unless it names the current role.
                    Ok(by) => step.run.push(format!("SET ROLE {by}; {sql} RESET ROLE;")),
                    Err(e) => step.by_hand.push(e.to_string()),
                }
            }
            if other_grantors(item).count() < item.grantors.len() {
                step.run.push(sql.clone());
            }
        }
        Family::Oracle => {
            step.instead.clone_from(sql);
            let who = &item.principal;
            let others = oracle_grantors(item);
            // Oracle has no form of this statement that fails instead of reaching further.
            let losing = target.losing_unasked(item);
            if !losing.is_empty() {
                step.by_hand.push(format!(
                    "{who} passed this right on, and Oracle takes it from them together with {who}: {}. These are not marked for revoking. Have the owner grant it to them directly first, or mark them as well, then run{}: {sql}",
                    target.name_them(&losing),
                    signed_in_as(&others),
                ));
            }
            let perhaps = target.perhaps_losing(item);
            if !perhaps.is_empty() {
                step.by_hand.push(format!(
                    "{who} may pass this right on, and the review does not say who gave it to {}. Oracle takes it from everyone who got it from {who}. Look at GRANTOR in DBA_TAB_PRIVS and DBA_COL_PRIVS first, then run{}: {sql}",
                    target.name_them(&perhaps),
                    signed_in_as(&others),
                ));
            }
            if !item.columns.is_empty() {
                step.by_hand.push(format!(
                    "Oracle can only revoke {} from every column of {} at once. Revoke it from the whole object{}, then grant it again on the columns that should stay: {sql}",
                    item.entitlement,
                    item.resource.as_deref().unwrap_or("the object"),
                    signed_in_as(&others),
                ));
            }
            if !step.by_hand.is_empty() {
                return step;
            }
            if item.grantors.is_empty() || others.len() < item.grantors.len() {
                step.run.push(sql.clone());
            }
            for by in others {
                step.by_hand.push(format!(
                    "This grant came from {by}, and Oracle lets only {by} take it back. Sign in as {by} and run: {sql}"
                ));
            }
        }
        _ => step
            .run
            .push(format!("{}{cascade};", sql.trim_end_matches(';'))),
    }
    step
}

/// Oracle lets only the grantor take a grant back.
fn signed_in_as(grantors: &[String]) -> String {
    if grantors.is_empty() {
        String::new()
    } else {
        format!(", signed in as {}", grantors.join(" and then as "))
    }
}

fn render(target: &Target, change: &HypotheticalChange) -> Step {
    match adapter_for(target.server.engine).render_change(change) {
        Ok(script) => Step {
            run: script.forward_sql,
            warnings: script
                .warnings
                .iter()
                .map(|w| w.to_string())
                // About a rollback this script does not have, and a CASCADE it does not use.
                .filter(|w| {
                    !w.contains("rollback") && !w.contains("CASCADE") && !w.contains("cascades")
                })
                .collect(),
            ..Step::default()
        },
        Err(e) => Step::by_hand(format!("No statement could be written: {}", &*e.reason)),
    }
}

/// The adapters also take names people type, and fold or split those. Quoted, a name is exact.
fn exact(family: Family, id: &str) -> NativeId {
    match family {
        Family::Oracle => NativeId::new(quote_ansi_ident(id).unwrap_or_else(|_| id.to_string())),
        _ => NativeId::new(id),
    }
}

fn principal(family: Family, item: &AccessItem) -> NativeId {
    if item.has_flag(AccountFlag::Public) {
        return NativeId::new(&item.principal_id);
    }
    exact(family, &item.principal_id)
}

/// The resource with each part of its name quoted. `None` when a dot inside a name leaves more
/// than one way to split it.
fn exact_resource(family: Family, id: &str) -> Option<String> {
    let quote = |part: &str| match family {
        Family::SqlServer => quote_tsql_ident(part).ok(),
        Family::Postgres | Family::Oracle => quote_ansi_ident(part).ok(),
        Family::MySql => Some(part.to_string()),
    };
    if family == Family::MySql {
        let name = id.strip_suffix(".*").unwrap_or(id);
        let dots = name.matches('.').count();
        let whole = name.len() < id.len();
        return (dots <= usize::from(!whole)).then(|| id.to_string());
    }
    if family == Family::Oracle
        && let Some(schema) = id.strip_prefix("schema:")
    {
        return Some(format!("schema:{}", quote(schema)?));
    }
    // A routine's argument types have dots of their own.
    let (name, arguments) = match id.find('(') {
        Some(n) if family == Family::Postgres => id.split_at(n),
        _ => (id, ""),
    };
    // `schema:x`, `principal:x` and the like are one name; the adapters quote it whole.
    let prefixed = id
        .split_once(':')
        .is_some_and(|(prefix, _)| matches!(prefix, "schema" | "principal" | "server"));
    if prefixed || !name.contains('.') {
        return Some(id.to_string());
    }
    let (container, object) = name.split_once('.')?;
    if object.contains('.') {
        return None;
    }
    Some(format!(
        "{}.{}{arguments}",
        quote(container)?,
        quote(object)?
    ))
}

/// Stops the account from signing in rather than dropping it: a drop loses its rights and history,
/// and cannot be undone.
fn account(target: &Target, item: &AccessItem) -> Step {
    let id = item.principal_id.as_str();
    let connect = |right: &str, name: String| {
        by_grantor(
            target,
            item,
            Step::run(format!("REVOKE {right} FROM {name};")),
        )
    };
    let sql = match target.family {
        Family::SqlServer => {
            let login = id.strip_prefix("server:");
            let name = match quote_tsql_ident(login.unwrap_or(id)) {
                Ok(name) => name,
                Err(e) => return Step::by_hand(e.to_string()),
            };
            match (login.is_some(), item.principal_kind == PrincipalKind::Group) {
                // SQL Server cannot disable a login that stands for a Windows group.
                (true, true) => return connect("CONNECT SQL", name),
                (true, false) => Ok(format!("ALTER LOGIN {name} DISABLE;")),
                (false, _) => {
                    let system = item.database.as_deref().is_some_and(|d| {
                        ["master", "tempdb", "msdb"].contains(&d.to_lowercase().as_str())
                    });
                    if system && id.eq_ignore_ascii_case("guest") {
                        return Step::by_hand(
                            "SQL Server needs guest in master, tempdb and msdb. Leave it there.",
                        );
                    }
                    return connect("CONNECT", name);
                }
            }
        }
        Family::Postgres => quote_ansi_ident(id).map(|n| format!("ALTER ROLE {n} NOLOGIN;")),
        Family::MySql => {
            sql_account(target.server.engine, id).map(|n| format!("ALTER USER {n} ACCOUNT LOCK;"))
        }
        Family::Oracle => quote_ansi_ident(id).map(|n| format!("ALTER USER {n} ACCOUNT LOCK;")),
    };
    match sql {
        Ok(sql) => Step::run(sql),
        Err(e) => Step::by_hand(e.to_string()),
    }
}

fn postgres_database(item: &AccessItem, database: &str) -> Step {
    const KNOWN: [&str; 4] = ["CONNECT", "CREATE", "TEMPORARY", "TEMP"];
    if !KNOWN.contains(&item.entitlement_id.as_str()) {
        return Step::by_hand(format!("Unknown privilege {}.", item.entitlement_id));
    }
    let who = if item.has_flag(AccountFlag::Public) {
        Ok("PUBLIC".to_string())
    } else {
        quote_ansi_ident(&item.principal_id)
    };
    match (quote_ansi_ident(database), who) {
        (Ok(db), Ok(who)) => Step::run(format!(
            "REVOKE {} ON DATABASE {db} FROM {who};",
            item.entitlement_id
        )),
        _ => Step::by_hand("The database or role name cannot be quoted."),
    }
}

/// Whether the account is in the group. `Some(false)` when only a name without a domain says so.
pub(super) fn membership_of(
    target: &Target,
    group: &GroupExpansion,
    item: &AccessItem,
) -> Option<bool> {
    // The user's own name may be anything; the login is the one a Windows group lists.
    let account = item.login.as_deref().unwrap_or(&item.principal);
    let bare = |name: &str| !name.contains('\\') && !name.contains('@');
    // A SQL Server login with a password is in no Windows group, even if someone there has its name.
    if target.family == Family::SqlServer && bare(account) {
        return None;
    }
    let account = account.trim().to_lowercase();
    let mut found = None;
    for member in &group.members {
        let name = member.name.trim().to_lowercase();
        if name == account {
            return Some(true);
        }
        let possible = bare(&name) && !bare(&account) && same_account(&name, &account);
        if possible || target.family != Family::SqlServer && same_account(&name, &account) {
            found = Some(false);
        }
    }
    found
}

/// A holder of rights the account has once the decisions are carried out.
#[derive(Clone)]
pub(super) struct Source {
    /// Empty for the account itself and its login.
    pub how: String,
    /// Always there, rather than after `SET ROLE` or if a name means the same person.
    pub certain: bool,
    /// The account can become this role, which also gives it the role's PostgreSQL attributes.
    pub becomes: bool,
}

pub(super) type Place = (Option<String>, String);

/// Only SQL Server has separate principals in each database. Elsewhere a role is the same one
/// everywhere, whichever database a right was read in.
pub(super) fn place(family: Family, database: Option<&String>, id: &str) -> Place {
    let database = database.filter(|_| family == Family::SqlServer);
    (database.cloned(), id.to_string())
}

/// Itself, its login, PUBLIC, its groups, and the roles that lead on from there.
pub(super) fn sources(target: &Target, item: &AccessItem) -> BTreeMap<Place, Source> {
    let family = target.family;
    let own = |how: &str, certain| Source {
        how: how.to_string(),
        certain,
        becomes: how.is_empty(),
    };
    let mut found = BTreeMap::new();
    found.insert(
        place(family, item.database.as_ref(), &item.principal_id),
        own("", true),
    );
    if let Some(login) = item.login.as_ref().filter(|_| family == Family::SqlServer) {
        found.insert((None, format!("server:{login}")), own("", true));
    }
    let groups: Vec<(&str, bool)> = target
        .review
        .groups
        .iter()
        .filter(|g| g.server == item.server)
        .filter_map(|g| Some((g.group.as_str(), membership_of(target, g, item)?)))
        .collect();
    for i in target.items() {
        let here =
            family != Family::SqlServer || i.database.is_none() || i.database == item.database;
        let at = place(family, i.database.as_ref(), &i.principal_id);
        if !here || found.contains_key(&at) {
            continue;
        }
        if i.has_flag(AccountFlag::Public) {
            found.insert(at, own("PUBLIC", true));
        } else if let Some((_, certain)) = groups.iter().find(|(g, _)| {
            i.principal.eq_ignore_ascii_case(g)
                || i.login
                    .as_deref()
                    .is_some_and(|l| l.eq_ignore_ascii_case(g))
        }) {
            found.insert(at, own(&format!("the group {}", i.principal), *certain));
        }
    }
    let memberships: Vec<(Place, Place, &AccessItem)> = target
        .items()
        .filter(|i| i.kind == AssignmentKind::RoleMembership && !target.is_revoked(i))
        .map(|i| {
            let database = i.database.as_ref();
            (
                place(family, database, &i.principal_id),
                place(family, database, &i.entitlement_id),
                i,
            )
        })
        .collect();
    // An older review does not say when a role applies, so it may or may not.
    let unknown = |m: &AccessItem| {
        family != Family::SqlServer && m.activation.is_none() && target.review.is_older_format()
    };
    let (unsure, memberships): (Vec<_>, Vec<_>) =
        memberships.into_iter().partition(|(_, _, m)| unknown(m));
    inherit(&mut found, &memberships, true);
    loop {
        let before = found.len();
        for (member, role, m) in &unsure {
            if let Some(from) = found.get(member).cloned()
                && !found.contains_key(role)
            {
                let how = format!("{}, if it applies", through(&from.how, m));
                found.insert(
                    role.clone(),
                    Source {
                        how,
                        certain: false,
                        becomes: from.becomes,
                    },
                );
            }
        }
        inherit(&mut found, &memberships, false);
        if found.len() == before {
            break;
        }
    }
    // PostgreSQL needs the SET option on every step; whoever may give out a role can add it.
    loop {
        let before = found.values().filter(|s| s.becomes).count();
        for (member, role, m) in &memberships {
            let by_switching = m.activation.is_some_and(|a| a.by_switching);
            let by_granting = family == Family::Postgres && m.can_grant;
            let Some(from) = found.get(member).filter(|s| s.becomes).cloned() else {
                continue;
            };
            if !by_switching && !by_granting {
                continue;
            }
            let after = if by_switching {
                "after SET ROLE"
            } else {
                "which it can give itself"
            };
            found
                .entry(role.clone())
                .and_modify(|s| s.becomes = true)
                .or_insert_with(|| Source {
                    how: format!("{} {after}", through(&from.how, m)),
                    certain: false,
                    becomes: true,
                });
        }
        if found.values().filter(|s| s.becomes).count() == before {
            break;
        }
    }
    inherit(&mut found, &memberships, false);
    found
}

fn through(via: &str, membership: &AccessItem) -> String {
    if via.is_empty() {
        format!("the role {}", membership.entitlement)
    } else {
        format!("{via} and the role {}", membership.entitlement)
    }
}

/// Follows memberships that work on their own, from the sources that are as certain as this.
fn inherit(
    found: &mut BTreeMap<Place, Source>,
    memberships: &[(Place, Place, &AccessItem)],
    certain: bool,
) {
    loop {
        let before = found.len();
        for (member, role, m) in memberships {
            if let Some(from) = found.get(member).filter(|s| s.certain == certain)
                && m.activation.is_none_or(|a| a.automatic)
                && !found.contains_key(role)
            {
                let how = through(&from.how, m);
                found.insert(
                    role.clone(),
                    Source {
                        how,
                        certain,
                        becomes: false,
                    },
                );
            }
        }
        if found.len() == before {
            return;
        }
    }
}

/// The row that lets this account sign in, if the review has one.
fn sign_in_rows<'a>(target: &Target<'a>, item: &AccessItem) -> Vec<&'a AccessItem> {
    let login = item.login.as_ref().map(|l| format!("server:{l}"));
    target
        .items()
        .filter(|i| {
            i.kind == AssignmentKind::Account
                && (login.as_deref() == Some(i.principal_id.as_str())
                    || i.principal_id == item.principal_id
                        && (target.family != Family::SqlServer || i.database == item.database))
        })
        .collect()
}

/// Whether this script also stops the account from signing in, so that no other right matters.
fn is_shut_out(target: &Target, item: &AccessItem) -> bool {
    sign_in_rows(target, item).into_iter().any(|i| {
        let is_login = target.family != Family::SqlServer || i.principal_id.starts_with("server:");
        target.is_revoked(i)
            && if is_login {
                // SQL Server cannot disable a group, and its members may have logins of their own.
                i.principal_kind != PrincipalKind::Group
            } else {
                still_connects(target, i).is_empty()
            }
    })
}

/// Access this row stands for that the account keeps some other way, as far as the review shows,
/// and whether that is certain. Not a full calculation of effective access.
fn still_has(target: &Target, item: &AccessItem) -> Vec<(bool, String)> {
    const SHOWN: usize = 5;
    if item.denied
        || item.has_flag(AccountFlag::Public)
        || is_deny_role(target.family, item)
        || !matches!(
            item.kind,
            AssignmentKind::RoleMembership | AssignmentKind::Permission
        )
        || is_shut_out(target, item)
    {
        return Vec::new();
    }
    let who = &item.principal;
    let sources = sources(target, item);
    let off = sign_in_rows(target, item)
        .iter()
        .any(|i| i.has_flag(AccountFlag::Disabled) || i.has_flag(AccountFlag::CannotConnect));
    let mut out: Vec<(bool, String)> = Vec::new();
    let mut say = |certain: bool, line: String| {
        let certain = certain && !off;
        let line = if off {
            format!("{line} The account cannot sign in at the moment.")
        } else {
            line
        };
        if !out.iter().any(|(_, l)| *l == line) {
            out.push((certain, line));
        }
    };
    if item.kind == AssignmentKind::RoleMembership {
        let role = place(target.family, item.database.as_ref(), &item.entitlement_id);
        if let Some(source) = sources.get(&role) {
            let stays = if source.certain { "stays" } else { "may stay" };
            say(
                source.certain,
                format!(
                    "{who} {stays} in {}, reached through {}.",
                    item.entitlement, source.how
                ),
            );
        }
    }
    let held: Vec<Held> = target
        .items()
        .filter(|i| i.key != item.key)
        .filter_map(|i| Held::of(target, &sources, item, i))
        .collect();
    let denied = held
        .iter()
        .filter(|h| h.denies)
        .map(|h| (h.certain, h.row.resource_id == item.resource_id))
        .max();
    let lost: BTreeSet<&str> = target
        .own_columns_lost(item)
        .iter()
        .map(|i| i.key.as_str())
        .collect();
    for h in held.iter().filter(|h| !h.denies) {
        let i = h.row;
        if target.is_revoked(i) || lost.contains(i.key.as_str()) {
            continue;
        }
        let mut certain = h.certain;
        if let Some((sure, on_object)) = denied
            && !h.ignores_deny()
        {
            // A column grant outlives a DENY on its table, and a schema's owner may not be bound.
            let may = !i.columns.is_empty() && on_object || i.kind == AssignmentKind::Ownership;
            if sure && !may {
                continue;
            }
            certain = false;
        }
        match column_block(target, &sources, item, h) {
            Some(true) => continue,
            Some(false) => certain = false,
            None => {}
        }
        // Oracle takes a passed-on right back with the grantor's own.
        if target.family == Family::Oracle && grantor_loses(target, i) {
            certain = false;
        }
        let holds = i.describe();
        let part = !i.columns.is_empty() && item.columns.is_empty();
        let what = if part { "part of this" } else { "this" };
        certain &= !off;
        let line = match (h.source.how.as_str(), certain) {
            ("", true) => format!("{who} also has {holds}, which includes {what}."),
            ("", false) => format!("{who} also has {holds}, which may include {what}."),
            (via, true) => format!("{who} gets {what} through {via}, which has {holds}."),
            (via, false) => format!("{who} may get {what} through {via}, which has {holds}."),
        };
        say(certain, line);
    }
    // The certain ones first, so that shortening the list never hides them behind a maybe.
    out.sort_by_key(|(certain, _)| !certain);
    if out.len() > SHOWN {
        let more = out.split_off(SHOWN);
        let certain = more.iter().any(|(certain, _)| *certain);
        out.push((
            certain,
            format!(
                "{who} {} it in {} more ways.",
                if certain { "keeps" } else { "may keep" },
                more.len()
            ),
        ));
    }
    out
}

/// What in the later review still gives an account the access of a row that is gone, or a part of
/// it: `SELECT on hr.pay (staff)`. For a role that is what the role gave. Empty when the review shows
/// nothing, which does not prove that the account has no access.
pub(super) fn still_reaches(was: &Target, is: &Target, item: &AccessItem) -> Vec<String> {
    const SHOWN: usize = 5;
    let owner = owner_as_login(is, item);
    let item = owner.as_ref().unwrap_or(item);
    let same = |i: &AccessItem| {
        i.principal_id == item.principal_id
            && (i.database == item.database || i.database.is_none() || item.database.is_none())
    };
    // A login gets into its databases through a user. Without one, only what the login has on the
    // server still counts.
    let user = is.items().any(|i| {
        same(i) && (is.family != Family::SqlServer || i.database == item.database)
            || i.entitlement_id == item.principal_id
    });
    let in_group = is
        .review
        .groups
        .iter()
        .any(|g| g.server == item.server && membership_of(is, g, item).is_some());
    let through_login = !user && !in_group;
    let there = !through_login || signs_in(is, item);
    let off = is
        .items()
        .any(|i| i.kind == AssignmentKind::Account && same(i) && i.has_flag(AccountFlag::Disabled));
    if !there || off || item.denied {
        return Vec::new();
    }
    let sources = sources(is, item);
    let mut ways = BTreeSet::new();
    let mut lost: Vec<AccessItem> = Vec::new();
    if item.kind == AssignmentKind::RoleMembership {
        let role = place(is.family, item.database.as_ref(), &item.entitlement_id);
        if sources.contains_key(&role) {
            let holder = |i: &AccessItem| place(is.family, i.database.as_ref(), &i.principal_id);
            ways.extend(
                is.items()
                    .filter(|i| i.kind == item.kind && sources.contains_key(&holder(i)))
                    .filter(|i| place(is.family, i.database.as_ref(), &i.entitlement_id) == role)
                    .map(|i| format!("{} ({})", i.entitlement, i.principal)),
            );
        }
        // What each role on the way up gives by its name is in no row.
        for role in roles_on_the_way(was, item) {
            if is_fixed_role(was, &role) || !fixed_data_rights(was.family, &role).is_empty() {
                let at = place(is.family, role.database.as_ref(), &role.entitlement_id);
                if let Some(from) = sources.get(&at) {
                    let through = is.items().find(|i| {
                        i.kind == AssignmentKind::RoleMembership
                            && place(is.family, i.database.as_ref(), &i.entitlement_id) == at
                            && sources.contains_key(&place(
                                is.family,
                                i.database.as_ref(),
                                &i.principal_id,
                            ))
                    });
                    let holder = through.map_or(from.how.as_str(), |i| i.principal.as_str());
                    ways.insert(format!("{} ({holder})", role.entitlement));
                }
            }
            lost.extend(fixed_data_rights(was.family, &role));
            lost.push(role);
        }
        lost.extend(given_by_role(was, item));
    } else {
        lost.push(item.clone());
    }
    let holds: Vec<&AccessItem> = is
        .items()
        .filter(|i| !i.denied && i.key != item.key && i.kind != AssignmentKind::Account)
        .filter(|i| !through_login || i.database.is_none() || owns_database(i))
        .filter(|i| {
            let on_database = i.kind == AssignmentKind::Ownership
                && i.resource_id
                    .as_deref()
                    .is_some_and(|r| r.starts_with("database:"));
            on_database
                || sources.contains_key(&place(is.family, i.database.as_ref(), &i.principal_id))
        })
        .collect();
    let more_than_rows = || {
        roles_on_the_way(was, item)
            .iter()
            .any(|r| is_fixed_role(was, r))
    };
    if owner.is_some() || more_than_rows() {
        let strong = holds
            .iter()
            .filter(|i| i.elevation != Elevation::None)
            .filter(|i| sources.contains_key(&holder_of(is.family, i)));
        ways.extend(strong.map(|i| format!("{} ({})", i.describe(), i.principal)));
    }
    for gone in &lost {
        for i in &holds {
            // Several narrower rights can add up to what is gone.
            let part = i.kind == AssignmentKind::Permission
                && gone.kind == i.kind
                && (i.database == gone.database || i.database.is_none() || gone.database.is_none())
                && {
                    let there = AccessItem {
                        resource_id: i.resource_id.clone(),
                        columns: i.columns.clone(),
                        ..gone.clone()
                    };
                    let gives = |wider, item| covers(is.family, wider, item) == Some(true);
                    gives(gone, i) || gives(gone, &there) && gives(i, &there)
                };
            if part || Held::of(is, &sources, gone, i).is_some_and(|h| !h.denies) {
                ways.insert(format!("{} ({})", i.describe(), i.principal));
            }
        }
    }
    let more = ways.len().saturating_sub(SHOWN);
    let mut out: Vec<String> = ways.into_iter().take(SHOWN).collect();
    if more > 0 {
        out.push(format!("+{more}"));
    }
    out
}

pub(super) fn owns_database(item: &AccessItem) -> bool {
    item.kind == AssignmentKind::Ownership
        && item
            .resource_id
            .as_deref()
            .is_some_and(|r| r.starts_with("database:"))
}

/// Who a row is about. SQL Server names a database's owner by login.
pub(super) fn holder_of(family: Family, row: &AccessItem) -> Place {
    if family == Family::SqlServer && owns_database(row) {
        return (None, format!("server:{}", row.principal_id));
    }
    place(family, row.database.as_ref(), &row.principal_id)
}

/// The row of a SQL Server database's owner, as one of the user that login has there now, or of the
/// login itself.
fn owner_as_login(target: &Target, item: &AccessItem) -> Option<AccessItem> {
    if target.family != Family::SqlServer || !owns_database(item) {
        return None;
    }
    let login = item.principal_id.clone();
    let user = target.items().find(|i| {
        i.kind == AssignmentKind::Account
            && i.database == item.database
            && i.login.as_deref() == Some(login.as_str())
    });
    Some(AccessItem {
        principal_id: user.map_or_else(|| format!("server:{login}"), |u| u.principal_id.clone()),
        login: Some(login),
        ..item.clone()
    })
}

/// Leaving a role also leaves the roles it is in: one row for each, this one included.
pub(super) fn roles_on_the_way(target: &Target, membership: &AccessItem) -> Vec<AccessItem> {
    roles_from(target, membership)
        .into_iter()
        .map(|(_, role)| {
            if role == membership.entitlement_id {
                return membership.clone();
            }
            let known = target
                .items()
                .find(|i| i.kind == AssignmentKind::RoleMembership && i.entitlement_id == role);
            AccessItem {
                entitlement: known.map_or_else(|| role.clone(), |i| i.entitlement.clone()),
                entitlement_id: role,
                ..membership.clone()
            }
        })
        .collect()
}

/// The review with the login of each SQL Server user on all its rows. Only the row of the account
/// itself is collected with it.
pub(super) fn with_logins(review: &AccessReview) -> AccessReview {
    let mut review = review.clone();
    let logins: BTreeMap<(String, Option<String>, String), String> = review
        .items
        .iter()
        .filter(|i| i.kind == AssignmentKind::Account)
        .filter_map(|i| {
            let at = (i.server.clone(), i.database.clone(), i.principal_id.clone());
            Some((at, i.login.clone()?))
        })
        .collect();
    let sql_server: BTreeSet<String> = review
        .servers
        .iter()
        .filter(|s| Family::of(s.engine) == Some(Family::SqlServer))
        .map(|s| s.address.clone())
        .collect();
    for i in review.items.iter_mut().filter(|i| i.login.is_none()) {
        // This row has the name of a login already. A user may have the same name and another login.
        if sql_server.contains(&i.server) && owns_database(i) {
            i.login = Some(i.principal_id.clone());
            continue;
        }
        let at = (i.server.clone(), i.database.clone(), i.principal_id.clone());
        i.login = logins.get(&at).cloned();
    }
    review
}

/// Whether the login of this row is still there and on.
pub(super) fn signs_in(target: &Target, item: &AccessItem) -> bool {
    item.login.as_ref().is_some_and(|login| {
        let id = format!("server:{login}");
        target.items().any(|i| {
            i.kind == AssignmentKind::Account
                && i.principal_id == id
                && !i.has_flag(AccountFlag::Disabled)
                && !i.has_flag(AccountFlag::CannotConnect)
        })
    })
}

/// A role that came with the server and gives things that are in no row of the review.
pub(super) fn is_fixed_role(target: &Target, membership: &AccessItem) -> bool {
    const SERVER: [&str; 8] = [
        "sysadmin",
        "serveradmin",
        "securityadmin",
        "processadmin",
        "setupadmin",
        "bulkadmin",
        "diskadmin",
        "dbcreator",
    ];
    let role = membership.entitlement_id.as_str();
    if membership.kind != AssignmentKind::RoleMembership || is_deny_role(target.family, membership)
    {
        return false;
    }
    let shipped = match target.family {
        Family::SqlServer => {
            let name = role.strip_prefix("server:").unwrap_or(role);
            // What these two give is known, see `given_by_role`.
            !matches!(role, "db_datareader" | "db_datawriter")
                && (SERVER.contains(&name) || name.starts_with("db_") || is_shipped_principal(name))
        }
        Family::Postgres => is_provider_role(role),
        Family::MySql | Family::Oracle => false,
    };
    shipped
        || target.review.built_in.iter().any(|b| {
            b.server == membership.server && !b.denied && b.principal.eq_ignore_ascii_case(role)
        })
}

/// The rights members of this role have through it.
pub(super) fn given_by_role(was: &Target, membership: &AccessItem) -> Vec<AccessItem> {
    let family = was.family;
    let holders = roles_from(was, membership);
    let mut given: Vec<AccessItem> = was
        .items()
        .filter(|i| !i.denied && i.kind != AssignmentKind::Account)
        .filter(|i| holders.contains(&place(family, i.database.as_ref(), &i.principal_id)))
        .cloned()
        .collect();
    given.extend(fixed_data_rights(family, membership));
    given
}

/// What these roles give is in no row.
fn fixed_data_rights(family: Family, membership: &AccessItem) -> Vec<AccessItem> {
    let fixed: &[&str] = match (family, membership.entitlement_id.as_str()) {
        (Family::SqlServer, "db_datareader") => &["SELECT"],
        (Family::SqlServer, "db_datawriter") => &["INSERT", "UPDATE", "DELETE"],
        _ => &[],
    };
    fixed
        .iter()
        .map(|right| AccessItem {
            kind: AssignmentKind::Permission,
            entitlement: (*right).to_string(),
            entitlement_id: (*right).to_string(),
            resource_id: Some(DATABASE_SCOPE.to_string()),
            ..membership.clone()
        })
        .collect()
}

/// A row that gives, or takes away, what the item gives.
struct Held<'a> {
    row: &'a AccessItem,
    source: Source,
    certain: bool,
    denies: bool,
}

impl<'a> Held<'a> {
    fn of(
        target: &Target,
        sources: &BTreeMap<Place, Source>,
        item: &AccessItem,
        row: &'a AccessItem,
    ) -> Option<Self> {
        let family = target.family;
        // Rights in another database are not these, even when the role is the same.
        if row.exception || row.database.is_some() && row.database != item.database {
            return None;
        }
        let on = row.resource_id.as_deref().unwrap_or_default();
        let source = sources.get(&holder_of(family, row))?.clone();
        // PostgreSQL gives a role's attributes only to a session that has become that role.
        if row.kind == AssignmentKind::Attribute && !source.becomes {
            return None;
        }
        let by_becoming = row.kind == AssignmentKind::Attribute && !source.how.is_empty();
        let denies = row.denied || is_deny_role(family, row);
        // A partial revoke in MySQL holds back only the right on every schema.
        let sure = if row.denied && family == Family::MySql {
            return None;
        } else {
            covers(family, row, item)?
        };
        let restricted = family == Family::MySql
            && on == MYSQL_GLOBAL
            && target.items().any(|r| {
                r.denied && r.principal_id == row.principal_id && covers(family, r, item).is_some()
            });
        if restricted {
            return None;
        }
        let certain = source.certain && sure && !by_becoming;
        Some(Self {
            row,
            source,
            certain,
            denies,
        })
    }

    /// SQL Server does not check permissions for sysadmin and for the owner of the database.
    fn ignores_deny(&self) -> bool {
        match self.row.kind {
            AssignmentKind::RoleMembership => self.row.entitlement_id == "server:sysadmin",
            AssignmentKind::Ownership => self
                .row
                .resource_id
                .as_deref()
                .is_some_and(|on| on.starts_with("database:")),
            _ => false,
        }
    }
}

/// On SQL Server, whether the revoked column stays closed although the account holds `held`. See
/// `taken_out` in `items.rs`: only the same right on the table or the column opens it again.
fn column_block(
    target: &Target,
    sources: &BTreeMap<Place, Source>,
    item: &AccessItem,
    held: &Held,
) -> Option<bool> {
    if target.family != Family::SqlServer
        || item.columns.is_empty()
        || item.kind != AssignmentKind::Permission
        || held.ignores_deny()
        || held.row.kind == AssignmentKind::Ownership
    {
        return None;
    }
    let same_right = |r: &AccessItem| {
        r.kind == item.kind
            && r.database == item.database
            && r.resource_id == item.resource_id
            && r.entitlement_id == item.entitlement_id
    };
    let shares_grantor = |a: &AccessItem, b: &AccessItem| {
        a.grantors.is_empty()
            || b.grantors.is_empty()
            || a.grantors.iter().all(|g| b.grantors.contains(g))
    };
    // This revoke leaves a gap itself when the same grantor's right on the table stays.
    let makes_gap = target.items().any(|r| {
        same_right(r)
            && r.principal_id == item.principal_id
            && r.columns.is_empty()
            && !r.denied
            && !target.is_revoked(r)
            && (shares_grantor(r, item) || shares_grantor(item, r))
    });
    let holes: Vec<(&AccessItem, bool)> = target
        .items()
        .filter(|r| {
            r.exception && same_right(r) && item.columns.iter().all(|c| r.columns.contains(c))
        })
        .filter_map(|r| {
            let at = place(target.family, r.database.as_ref(), &r.principal_id);
            Some((r, sources.get(&at)?.certain))
        })
        .chain(makes_gap.then_some((item, true)))
        .collect();
    let certain = holes.iter().map(|(_, certain)| *certain).max()?;
    let i = held.row;
    let punctured = holes
        .iter()
        .any(|(h, _)| h.principal_id == i.principal_id && shares_grantor(i, h));
    if same_right(i) && !punctured {
        return None;
    }
    Some(certain)
}

/// Whether someone who granted this row loses the same right to this script.
fn grantor_loses(target: &Target, item: &AccessItem) -> bool {
    target.items().any(|i| {
        i.kind == item.kind
            && i.resource_id == item.resource_id
            && i.entitlement_id == item.entitlement_id
            && target.is_revoked(i)
            && item.grantors.iter().any(|g| g == grantor_name(i))
    })
}

/// Whether holding `wider` gives what `item` gives: `Some(true)` when it does, `Some(false)` when
/// it may.
pub(super) fn covers(family: Family, wider: &AccessItem, item: &AccessItem) -> Option<bool> {
    let right = item.entitlement_id.as_str();
    let has = wider.entitlement_id.as_str();
    let resource = item.resource_id.as_deref().unwrap_or_default();
    let on = wider.resource_id.as_deref().unwrap_or_default();
    let yes = |it: bool| it.then_some(true);
    if item.kind == AssignmentKind::RoleMembership {
        // Rights a role gives by its name; what other roles give is in rows of their own.
        return match (family, wider.kind, has) {
            (Family::SqlServer, AssignmentKind::RoleMembership, "server:sysadmin")
            | (Family::Postgres, AssignmentKind::Attribute, "SUPERUSER") => Some(true),
            (Family::SqlServer, AssignmentKind::RoleMembership, "db_owner") => {
                yes(item.database.is_some() && right.starts_with("db_"))
            }
            _ => None,
        };
    }
    let is_object = resource.contains('.') && !resource.starts_with("other:");
    let is_schema = resource.starts_with("schema:");
    let schema = resource
        .strip_prefix("schema:")
        .or_else(|| resource.split_once('.').map(|(schema, _)| schema))
        .filter(|_| is_object || is_schema);
    let in_schema = |id: &str| {
        id.strip_prefix("schema:")
            .is_some_and(|s| Some(s) == schema)
    };
    let data =
        is_object || family == Family::SqlServer && (is_schema || resource == DATABASE_SCOPE);
    let reads = right == "SELECT" && data;
    let writes = matches!(right, "INSERT" | "UPDATE" | "DELETE") && data;
    match wider.kind {
        AssignmentKind::RoleMembership => match (family, has) {
            (Family::SqlServer, "server:sysadmin" | "db_owner") => Some(true),
            (Family::SqlServer, "db_datareader" | "db_denydatareader") => yes(reads),
            (Family::SqlServer, "db_datawriter" | "db_denydatawriter") => yes(writes),
            (Family::Postgres, "pg_read_all_data") => yes(reads || right == "USAGE" && is_schema),
            (Family::Postgres, "pg_write_all_data") => yes(writes || right == "USAGE" && is_schema),
            _ => None,
        },
        AssignmentKind::Attribute => yes(family == Family::Postgres && has == "SUPERUSER"),
        AssignmentKind::Ownership => {
            if on == resource
                || family == Family::SqlServer && (on.starts_with("database:") || in_schema(on))
            {
                return Some(true);
            }
            // The review keeps one row for all the objects an account owns in a schema.
            let some_there = schema.is_some_and(|s| {
                on == format!("objects in {}", short_name(family, &format!("schema:{s}")))
            });
            (some_there && is_object).then_some(false)
        }
        AssignmentKind::Permission => {
            let same_place = on == resource;
            if family == Family::Oracle && !same_place {
                // ANY rights do not reach what SYS owns.
                let any = has.strip_suffix(" ANY TABLE");
                if !is_object || schema == Some("SYS") || !(on == "SYSTEM" || in_schema(on)) {
                    return None;
                }
                return match (any, right) {
                    // On a sequence these are other rights, and the row may not say what it is on.
                    (Some(verb @ ("SELECT" | "ALTER")), _) if verb == right => {
                        Some(!item.columns.is_empty())
                    }
                    (Some(verb), _) if verb == right => Some(true),
                    (Some("SELECT"), "READ") => Some(true),
                    (Some("READ"), "SELECT") => Some(false),
                    _ => None,
                };
            }
            let is_all = has == MYSQL_ALL && family == Family::MySql;
            // `ALL PRIVILEGES` never includes the right to pass rights on.
            if is_all && right == "GRANT OPTION" && !wider.can_grant {
                return None;
            }
            let same_right = has == right
                || is_all
                || has == "SELECT" && right == "READ" && family == Family::Oracle
                || family == Family::SqlServer
                    && (has == "CONTROL"
                        || has == "CONTROL SERVER"
                        || has == "SELECT ALL USER SECURABLES" && reads);
            // READ lets someone query, but not lock rows.
            let nearly = family == Family::Oracle && has == "READ" && right == "SELECT"
                // Dynamic privileges, and others the row for ALL does not list one by one.
                || is_all && has != right && right != "GRANT OPTION" && !MYSQL_EVERY.contains(&right);
            let wide_enough = same_place
                || match family {
                    Family::SqlServer => {
                        on == "server:current" || on == DATABASE_SCOPE || in_schema(on)
                    }
                    Family::MySql => {
                        on == MYSQL_GLOBAL
                            || on
                                .strip_suffix(".*")
                                .is_some_and(|db| Some(db.replace('\\', "").as_str()) == schema)
                    }
                    _ => false,
                };
            if !wide_enough || !(same_right || nearly) {
                return None;
            }
            let columns =
                wider.columns.is_empty() || item.columns.iter().all(|c| wider.columns.contains(c));
            // For a whole table, a right on some of its columns is a part that stays.
            (columns && (!wider.denied || !item.columns.is_empty() || wider.columns.is_empty()))
                .then_some(!nearly)
        }
        AssignmentKind::Account => None,
    }
}

/// What someone stops being held back by when they leave a Windows group.
fn leaving_group(target: &Target, group: &str) -> String {
    let held = held_by_group(target, group);
    if held.is_empty() {
        String::new()
    } else {
        format!(
            " The group also holds its members back, so leaving it may open something: {}.",
            name_them(&held.restrictions, &held.built_in)
        )
    }
}

/// After its own CONNECT is gone, an account still gets in through a role or a stronger right.
/// What a person has to do about each of those that is not marked for revoking as well.
fn still_connects<'a>(target: &Target<'a>, item: &'a AccessItem) -> Vec<String> {
    let id = item.principal_id.as_str();
    let login_id = item.login.as_ref().map(|l| format!("server:{l}"));
    // A login is switched off as a whole, whatever rights it has. A Windows group cannot be.
    let is_group = item.principal_kind == PrincipalKind::Group;
    if target.family != Family::SqlServer || id.starts_with("server:") && !is_group {
        return Vec::new();
    }
    let login_goes = target.items().any(|i| {
        i.kind == AssignmentKind::Account
            && login_id.as_deref() == Some(i.principal_id.as_str())
            && i.principal_kind != PrincipalKind::Group
            && target.is_revoked(i)
    });
    if login_goes {
        return Vec::new();
    }
    let who = &item.principal;
    let mut out = Vec::new();
    for route in &item.connects_through {
        let holder = match (&login_id, route.server_wide) {
            (Some(login), true) => login.as_str(),
            _ => id,
        };
        let row = target.items().find(|i| {
            i.principal_id == holder
                && !i.denied
                && (route.server_wide || i.database == item.database)
                && match &route.member_of {
                    Some(role) => {
                        i.kind == AssignmentKind::RoleMembership && i.entitlement_id == *role
                    }
                    None => i.kind == AssignmentKind::Permission && i.entitlement_id == route.right,
                }
        });
        if row.is_some_and(|i| target.is_revoked(i)) {
            continue;
        }
        let how_to = row.map_or_else(String::new, |i| {
            let step = guard(target, i, plain_step(target, i), true);
            if step.run.is_empty() {
                format!("read this first: {}", step.by_hand.join(" "))
            } else {
                format!("run: {}", step.run.join(" "))
            }
        });
        let how = match route.member_of.as_deref() {
            Some("public" | "server:public") => format!(
                "Everyone can still connect, {who} included, because public holds {}. Revoke that from public if it should not be so.",
                route.right
            ),
            Some(role) if row.is_none() => format!(
                "{who} can still connect through {role}. Take {who} out of it, or revoke the access of {role}.{}",
                leaving_group(target, role)
            ),
            Some(role) => {
                let role = role.strip_prefix("server:").unwrap_or(role);
                let role = if role.eq_ignore_ascii_case(&route.right) {
                    role.to_string()
                } else {
                    format!("{role}, which gives {}", route.right)
                };
                format!(
                    "{who} can still connect through the role {role}. Mark that membership for revoking as well, or {how_to}"
                )
            }
            None => format!(
                "{who} can still connect, because {} includes it. Mark that right for revoking as well, or {how_to}",
                route.right
            ),
        };
        if !out.contains(&how) {
            out.push(how);
        }
    }
    // `connects_through` names groups only for accounts with no way in of their own.
    for group in &target.review.groups {
        let listed = item
            .connects_through
            .iter()
            .any(|r| r.member_of.as_deref() == Some(group.group.as_str()));
        let open = target.items().any(|i| {
            i.kind == AssignmentKind::Account
                && i.database == item.database
                && i.principal.eq_ignore_ascii_case(&group.group)
                && !i.has_flag(AccountFlag::CannotConnect)
                && !i.has_flag(AccountFlag::Disabled)
                && !target.is_revoked(i)
        });
        if group.server != item.server || !open || listed {
            continue;
        }
        let group_name = &group.group;
        match membership_of(target, group, item) {
            Some(true) => out.push(format!(
                "{who} can still connect through the group {group_name}. Take {who} out of it, or revoke the access of {group_name}.{}",
                leaving_group(target, group_name)
            )),
            Some(false) => out.push(format!(
                "{who} may still connect through the group {group_name}, which lists that name without a domain. Find out whether it is the same person, then take {who} out of it or revoke the access of {group_name}.{}",
                leaving_group(target, group_name)
            )),
            None => {}
        }
    }
    out
}
