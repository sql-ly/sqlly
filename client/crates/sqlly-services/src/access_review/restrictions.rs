//! What a server holds accounts back with, beyond giving them nothing: a DENY, a column taken out of
//! a grant, a role that only takes access away, a partial revoke, and in MySQL the better-matching
//! grant that keeps another one from applying. Ending one gives access.
//!
//! Nothing here works out whether access would really follow. A restriction that could concern an
//! account and a place counts, whatever else the review shows. Attempts to prove the opposite have
//! been wrong each time: another step, another role or an unread right made the difference.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

use super::items::{Family, MYSQL_GLOBAL};
use super::model::*;
use super::revoke::{Place, Source, Target, membership_of, place, sources};
use crate::security_simulator::PrincipalKind;
use crate::security_simulator::adapters::mysql::parse_mysql_account;

/// Restrictions and access named in one line of the script.
const SHOWN: usize = 5;

/// Accounts looked at to name what the review shows. Beyond it, the line says there may be more.
const MAX_AFFECTED: usize = 200;

/// Its members cannot read, or cannot write, whatever else they hold.
pub(super) fn is_deny_role(family: Family, item: &AccessItem) -> bool {
    item.kind == AssignmentKind::RoleMembership && is_denying(family, &item.entitlement_id)
}

pub(super) fn is_denying(family: Family, role: &str) -> bool {
    family == Family::SqlServer && matches!(role, "db_denydatareader" | "db_denydatawriter")
}

/// PostgreSQL and Oracle only ever add rights up.
pub(super) fn has_restrictions(family: Family) -> bool {
    matches!(family, Family::SqlServer | Family::MySql)
}

/// Who is in what on one server, whether or not the role applies at the moment and whatever was
/// decided about it.
#[derive(Default)]
pub(super) struct Links<'a> {
    up: BTreeMap<Place, BTreeSet<Place>>,
    down: BTreeMap<Place, BTreeSet<Place>>,
    /// Holders everyone in their database, or on the server, has the rights of.
    public: BTreeSet<Place>,
    /// One row for each account, to name it by.
    rows: BTreeMap<Place, &'a AccessItem>,
    restrictions: Vec<&'a AccessItem>,
    /// DENYs that came with the server. They hold people back all the same.
    built_in: Vec<&'a BuiltInRight>,
}

impl<'a> Links<'a> {
    fn of(target: &Target<'a>) -> Self {
        let family = target.family;
        let mut links = Self::default();
        for i in target.items() {
            let at = holder(family, i);
            if i.has_flag(AccountFlag::Public) {
                links.public.insert(at.clone());
            }
            if i.kind == AssignmentKind::RoleMembership {
                links.add(
                    at.clone(),
                    place(family, i.database.as_ref(), &i.entitlement_id),
                );
            }
            if family == Family::SqlServer
                && i.database.is_some()
                && let Some(login) = &i.login
            {
                links.add(at.clone(), (None, format!("server:{login}")));
            }
            if i.denied || is_deny_role(family, i) {
                links.restrictions.push(i);
            }
            links.rows.entry(at).or_insert(i);
        }
        for b in target.review.built_in.iter() {
            if b.server != target.address() || family != Family::SqlServer {
                continue;
            }
            let at = (b.database.clone(), b.principal.clone());
            if b.denied || is_denying(family, &b.entitlement) {
                links.built_in.push(b);
            }
            // A membership has no resource. Anything else without one links to a role nobody has.
            if b.resource.is_none() {
                links.add(at, (b.database.clone(), b.entitlement.clone()));
            }
        }
        let accounts: Vec<(Place, &AccessItem)> =
            links.rows.iter().map(|(at, i)| (at.clone(), *i)).collect();
        for g in target.review.groups.iter() {
            for (to, group) in &accounts {
                if group.server != g.server || !is_group(g, group) {
                    continue;
                }
                for (at, i) in &accounts {
                    let same_place = at.0.is_none() || to.0.is_none() || at.0 == to.0;
                    let may_be_in = membership_of(target, g, i).is_some()
                        || g.status != GroupStatus::Expanded && is_windows(i);
                    if at != to && same_place && may_be_in {
                        links.add(at.clone(), to.clone());
                    }
                }
            }
        }
        links
    }

    fn add(&mut self, member: Place, of: Place) {
        self.down
            .entry(of.clone())
            .or_default()
            .insert(member.clone());
        self.up.entry(member).or_default().insert(of);
    }

    /// These and everything they are in.
    fn above(&self, start: BTreeSet<Place>) -> BTreeSet<Place> {
        let mut found = follow(&self.up, start);
        let everyone = self
            .public
            .iter()
            .filter(|p| p.0.is_none() || found.iter().any(|f| f.0.is_none() || f.0 == p.0));
        let everyone: Vec<Place> = everyone.cloned().collect();
        found.extend(everyone);
        found
    }

    /// These and everyone in them.
    fn below(&self, mut start: BTreeSet<Place>) -> BTreeSet<Place> {
        loop {
            let found = follow(&self.down, start.clone());
            let mut all = found.clone();
            for p in found.iter().filter(|p| self.public.contains(*p)) {
                let there = |at: &&Place| p.0.is_none() || at.0 == p.0;
                all.extend(self.rows.keys().filter(there).cloned());
            }
            if all.len() == start.len() {
                return all;
            }
            start = all;
        }
    }
}

fn follow(links: &BTreeMap<Place, BTreeSet<Place>>, start: BTreeSet<Place>) -> BTreeSet<Place> {
    let mut found = start.clone();
    let mut next: Vec<Place> = start.into_iter().collect();
    while let Some(at) = next.pop() {
        for to in links.get(&at).into_iter().flatten() {
            if found.insert(to.clone()) {
                next.push(to.clone());
            }
        }
    }
    found
}

/// Built when first asked for, and kept for the other steps on the same server.
#[derive(Default)]
pub(super) struct LinksCell<'a>(OnceCell<Links<'a>>);

impl<'a> LinksCell<'a> {
    fn get(&self, target: &Target<'a>) -> &Links<'a> {
        self.0.get_or_init(|| Links::of(target))
    }
}

fn holder(family: Family, item: &AccessItem) -> Place {
    place(family, item.database.as_ref(), &item.principal_id)
}

fn is_group(g: &GroupExpansion, item: &AccessItem) -> bool {
    g.group.eq_ignore_ascii_case(&item.principal)
        || item
            .login
            .as_deref()
            .is_some_and(|l| g.group.eq_ignore_ascii_case(l))
}

fn is_windows(item: &AccessItem) -> bool {
    item.login
        .as_deref()
        .unwrap_or(&item.principal)
        .contains(['\\', '@'])
}

/// What holds back, or may hold back, someone a step concerns.
#[derive(Default)]
pub(super) struct Held<'a> {
    /// DENYs, columns taken out of a grant, partial revokes and roles that deny.
    pub restrictions: Vec<&'a AccessItem>,
    /// The same, for what came with the server.
    pub built_in: Vec<&'a BuiltInRight>,
    /// MySQL: grants that this one, or one like it, may keep from applying.
    pub rivals: Vec<&'a AccessItem>,
}

impl Held<'_> {
    pub fn is_empty(&self) -> bool {
        self.restrictions.is_empty() && self.built_in.is_empty() && self.rivals.is_empty()
    }
}

/// Everything that holds back the account of this row, a role it is in or someone in it, on
/// something the row could be about.
pub(super) fn concerning<'a>(target: &Target<'a>, item: &AccessItem) -> Held<'a> {
    let family = target.family;
    if !has_restrictions(family) {
        return Held::default();
    }
    let links = target.links.get(target);
    let own = BTreeSet::from([holder(family, item)]);
    let mut kin = links.above(own.clone());
    kin.extend(links.below(own));
    Held {
        restrictions: links
            .restrictions
            .iter()
            .copied()
            .filter(|r| r.key != item.key && may_overlap(family, item, r))
            .filter(|r| holds_for(family, r, &kin))
            .collect(),
        built_in: built_in_for(target, &kin, item.database.as_ref()),
        rivals: rivals(target, item),
    }
}

/// What came with the server and holds one of these back in this database, or in any for `None`.
/// The review keeps one copy, in `master`, of what every database of the server repeats.
fn built_in_for<'a>(
    target: &Target<'a>,
    kin: &BTreeSet<Place>,
    database: Option<&String>,
) -> Vec<&'a BuiltInRight> {
    target
        .links
        .get(target)
        .built_in
        .iter()
        .copied()
        .filter(|b| {
            let in_place = |of: &Option<String>| {
                *of == b.database
                    || b.is_master_or_none() && database.is_none_or(|d| Some(d) == of.as_ref())
            };
            let concerns = |name: &str| {
                kin.iter()
                    .any(|(of, id)| id.eq_ignore_ascii_case(name) && in_place(of))
            };
            (database.is_none() || b.is_master_or_none() || b.database.as_ref() == database)
                && (concerns(&b.principal) || !b.denied && concerns(&b.entitlement))
        })
        .collect()
}

fn holds_for(family: Family, restriction: &AccessItem, who: &BTreeSet<Place>) -> bool {
    who.contains(&holder(family, restriction))
        || is_deny_role(family, restriction)
            && who.contains(&place(
                family,
                restriction.database.as_ref(),
                &restriction.entitlement_id,
            ))
}

/// What a member of this role, or of any role above it, is held back with by being in it.
pub(super) fn held_by_role<'a>(target: &Target<'a>, membership: &AccessItem) -> Held<'a> {
    let family = target.family;
    let role = place(
        family,
        membership.database.as_ref(),
        &membership.entitlement_id,
    );
    Held {
        rivals: rivals(target, membership),
        ..held_by(target, BTreeSet::from([role]))
    }
}

/// This role and every role it is in.
pub(super) fn roles_from(target: &Target, membership: &AccessItem) -> BTreeSet<Place> {
    let role = place(
        target.family,
        membership.database.as_ref(),
        &membership.entitlement_id,
    );
    let links = target.links.get(target);
    follow(&links.up, BTreeSet::from([role]))
}

/// What being in this Windows group holds its members back with.
pub(super) fn held_by_group<'a>(target: &Target<'a>, group: &str) -> Held<'a> {
    let places = target
        .items()
        .filter(|i| {
            i.principal.eq_ignore_ascii_case(group)
                || i.login
                    .as_deref()
                    .is_some_and(|l| l.eq_ignore_ascii_case(group))
        })
        .map(|i| holder(target.family, i))
        .collect();
    held_by(target, places)
}

fn held_by<'a>(target: &Target<'a>, holders: BTreeSet<Place>) -> Held<'a> {
    if !has_restrictions(target.family) || holders.is_empty() {
        return Held::default();
    }
    let links = target.links.get(target);
    let above = links.above(holders);
    Held {
        restrictions: links
            .restrictions
            .iter()
            .copied()
            .filter(|r| holds_for(target.family, r, &above))
            .collect(),
        built_in: built_in_for(target, &above, None),
        rivals: Vec::new(),
    }
}

/// Whether two rows could be about the same thing: one names a place that holds, or may hold, the
/// other. Which right it is does not matter here.
fn may_overlap(family: Family, a: &AccessItem, b: &AccessItem) -> bool {
    match family {
        Family::SqlServer => {
            let (Some(x), Some(y)) = (&a.database, &b.database) else {
                return true;
            };
            x.eq_ignore_ascii_case(y)
                && match (&a.resource_id, &b.resource_id) {
                    (Some(x), Some(y)) => sql_server_overlap(x, y),
                    _ => true,
                }
        }
        Family::MySql => match (&a.resource_id, &b.resource_id) {
            (Some(x), Some(y)) => mysql_overlap(x, y),
            _ => true,
        },
        Family::Postgres | Family::Oracle => false,
    }
}

fn sql_server_overlap(a: &str, b: &str) -> bool {
    /// A schema, and the object when it names one. `None` for the database and for anything whose
    /// place the id does not tell.
    fn parts(id: &str) -> Option<(&str, Option<&str>)> {
        if let Some(schema) = id.strip_prefix("schema:") {
            return Some((schema, None));
        }
        let (schema, object) = id.split_once('.')?;
        (!id.contains([':', ' ']) && !object.contains('.')).then_some((schema, Some(object)))
    }
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    // No account lies in a schema.
    let account = |id: &str| id.starts_with("principal:");
    match (parts(a), parts(b)) {
        (Some((s, x)), Some((t, y))) => {
            s.eq_ignore_ascii_case(t) && x.zip(y).is_none_or(|(x, y)| x.eq_ignore_ascii_case(y))
        }
        (Some(_), None) => !account(b),
        (None, Some(_)) => !account(a),
        (None, None) => true,
    }
}

/// `shop.orders` names one table. In `sh\_op%.*` the database is a pattern.
fn mysql_parts(id: &str) -> (Vec<Piece>, Option<String>) {
    let literal = |s: &str| s.to_lowercase().chars().map(Piece::Is).collect();
    if let Some(database) = id.strip_suffix(".*") {
        let mut out = Vec::new();
        let mut rest = database.chars().flat_map(char::to_lowercase);
        while let Some(c) = rest.next() {
            out.push(match c {
                '\\' => Piece::Is(rest.next().unwrap_or('\\')),
                '%' => Piece::Any,
                '_' => Piece::One,
                c => Piece::Is(c),
            });
        }
        return (out, None);
    }
    match id.split_once('.') {
        // A routine has its type in front.
        Some((database, name)) => {
            let (kind, database) = database.split_once(':').unwrap_or(("", database));
            (
                literal(database),
                Some(format!("{kind}:{name}").to_lowercase()),
            )
        }
        None => (vec![Piece::Any], None),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Piece {
    Is(char),
    One,
    Any,
}

pub(super) fn mysql_overlap(a: &str, b: &str) -> bool {
    let ((x, t), (y, u)) = (mysql_parts(a), mysql_parts(b));
    t.zip(u).is_none_or(|(t, u)| t == u) && some_name_fits(&x, &y)
}

/// Whether one name can match both patterns.
fn some_name_fits(a: &[Piece], b: &[Piece]) -> bool {
    let mut fits = vec![vec![false; b.len() + 1]; a.len() + 1];
    for i in (0..=a.len()).rev() {
        for j in (0..=b.len()).rev() {
            fits[i][j] = match (a.get(i), b.get(j)) {
                (None, None) => true,
                (Some(Piece::Any), _) => fits[i + 1][j] || j < b.len() && fits[i][j + 1],
                (_, Some(Piece::Any)) => fits[i][j + 1] || i < a.len() && fits[i + 1][j],
                (Some(x), Some(y)) => {
                    let same = match (x, y) {
                        (Piece::Is(x), Piece::Is(y)) => x == y,
                        _ => true,
                    };
                    same && fits[i + 1][j + 1]
                }
                _ => false,
            };
        }
    }
    fits[0][0]
}

/// The user part of a MySQL account. Empty for everyone.
fn mysql_user(id: &str) -> String {
    parse_mysql_account(id).map_or_else(|| id.to_string(), |(user, _)| user)
}

/// For a database, and again for a table, MySQL uses one grant only: the one whose host and name fit
/// best, among those of every account with the same user name, any user, and the roles in use. When
/// it goes, the next one applies and may give more. When two fit equally well, the older one can win,
/// which no catalog shows, so every other match counts. Only grants on exactly the same name add up,
/// and only between the account signed in with and its roles.
pub(super) fn rivals<'a>(target: &Target<'a>, item: &AccessItem) -> Vec<&'a AccessItem> {
    let family = target.family;
    if family != Family::MySql {
        return Vec::new();
    }
    let level = |i: &AccessItem| {
        let on = i.resource_id.as_deref()?;
        let picked = on != MYSQL_GLOBAL && !on.starts_with("other:");
        (i.kind == AssignmentKind::Permission && !i.denied && picked)
            .then(|| (on.ends_with(".*"), i.principal_id.clone(), on.to_string()))
    };
    let links = target.links.get(target);
    // Whoever signs in with this, by itself or through a role, or as another account it matches.
    let own = links.below(BTreeSet::from([holder(family, item)]));
    let names: BTreeSet<String> = own.iter().map(|(_, id)| mysql_user(id)).collect();
    let sessions: BTreeSet<Place> = links
        .rows
        .keys()
        .filter(|at| {
            let user = mysql_user(&at.1);
            user.is_empty() || names.contains("") || names.contains(&user)
        })
        .cloned()
        .chain(own)
        .collect();
    let kin = links.above(sessions.clone());
    let users: BTreeSet<String> = kin.iter().map(|(_, id)| mysql_user(id)).collect();
    let matched: Vec<&AccessItem> = target
        .items()
        .filter(|i| level(i).is_some())
        .filter(|i| {
            let user = mysql_user(&i.principal_id);
            user.is_empty() || users.contains(&user)
        })
        .collect();
    // The rows that go: this one, or all the role gives.
    let going: Vec<&AccessItem> = match item.kind {
        AssignmentKind::Permission if level(item).is_some() => vec![item],
        AssignmentKind::RoleMembership => {
            let role = place(family, item.database.as_ref(), &item.entitlement_id);
            let given = links.above(BTreeSet::from([role]));
            matched
                .iter()
                .copied()
                .filter(|i| given.contains(&holder(family, i)))
                .collect()
        }
        _ => return Vec::new(),
    };
    matched
        .iter()
        .copied()
        .filter(|r| {
            going.iter().any(|g| {
                let (Some((of_database, mine, on)), Some((also, theirs, other))) =
                    (level(g), level(r))
                else {
                    return false;
                };
                let user = mysql_user(&theirs);
                let another_host = mine != theirs
                    && sessions.iter().any(|(_, account)| {
                        let signed_in = mysql_user(account);
                        *account != theirs
                            && (signed_in == user || signed_in.is_empty() || user.is_empty())
                    });
                of_database == also && (on != other || another_host) && may_overlap(family, g, r)
            })
        })
        .collect()
}

/// Whether, with this account gone, someone could sign in as another one that matches: MySQL tells
/// accounts with the same user name apart by host, and an account without a name takes anyone.
pub(super) fn another_account_matches(target: &Target, item: &AccessItem) -> bool {
    let user = mysql_user(&item.principal_id);
    target.family == Family::MySql
        && target.items().any(|i| {
            i.kind == AssignmentKind::Account && i.principal_id != item.principal_id && {
                let other = mysql_user(&i.principal_id);
                other.is_empty() || other == user
            }
        })
}

/// `DENY SELECT on hr.pay (held by no_pay)`, shortened.
pub(super) fn name_them(rows: &[&AccessItem], built_in: &[&BuiltInRight]) -> String {
    let mut names: Vec<String> = Vec::new();
    let came_with_it = built_in.iter().map(|b| {
        let deny = if b.denied { "DENY " } else { "" };
        let on = b
            .resource
            .as_ref()
            .map(|r| format!(" on {r}"))
            .unwrap_or_default();
        format!("{deny}{}{on} (held by {})", b.entitlement, b.principal)
    });
    let rows = rows
        .iter()
        .map(|r| format!("{} (held by {})", r.describe(), r.principal));
    for name in rows.chain(came_with_it) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    shorten(names, ", ")
}

fn shorten(mut lines: Vec<String>, between: &str) -> String {
    let more = lines.len().saturating_sub(SHOWN);
    lines.truncate(SHOWN);
    let mut out = lines.join(between);
    if more > 0 {
        out.push_str(&format!("{between}and {more} more"));
    }
    out
}

/// Where this account's rights come from, with the groups it may be in.
fn reach(target: &Target, who: &AccessItem) -> BTreeMap<Place, Source> {
    let mut found = sources(target, who);
    let review = target.review;
    let is = |g: &GroupExpansion, i: &AccessItem| {
        g.server == i.server
            && (g.group.eq_ignore_ascii_case(&i.principal)
                || i.login
                    .as_deref()
                    .is_some_and(|l| g.group.eq_ignore_ascii_case(l)))
    };
    let own = review.groups.iter().find(|g| is(g, who));
    let is_group = own.is_some()
        || who.principal_kind == PrincipalKind::Group
        || who.has_flag(AccountFlag::DirectoryGroup);
    let is_windows = who
        .login
        .as_deref()
        .unwrap_or(&who.principal)
        .contains(['\\', '@']);
    if !is_group && !is_windows {
        return found;
    }
    let is_open = |g: &GroupExpansion| g.status != GroupStatus::Expanded;
    for group in review.groups.iter().filter(|g| g.server == who.server) {
        if is(group, who) {
            continue;
        }
        let why = if !is_group {
            if !is_open(group) || membership_of(target, group, who).is_some() {
                continue;
            }
            "whose members are not all known"
        } else {
            let shares = own.is_some_and(|own| {
                own.members
                    .iter()
                    .any(|m| group.members.iter().any(|o| same_account(&m.name, &o.name)))
            });
            if !shares && !is_open(group) && own.is_some_and(|own| !is_open(own)) {
                continue;
            }
            "which may have the same members"
        };
        for i in target.items().filter(|i| is(group, i)) {
            if i.database.is_some() && who.database.is_some() && i.database != who.database {
                continue;
            }
            for (at, source) in sources(target, i) {
                let mut how = format!("the group {}, {why}", group.group);
                if !source.how.is_empty() {
                    how.push_str(&format!(", and {}", source.how));
                }
                found.entry(at).or_insert(Source {
                    how,
                    certain: false,
                    becomes: false,
                });
            }
        }
    }
    found
}

/// All the review shows the account and those in it hold where these restrictions are, whatever was
/// decided about it: it may be what opens. `also` are rows of others whose access counts too.
pub(super) fn other_access(
    target: &Target,
    item: &AccessItem,
    also: &[&AccessItem],
    restrictions: &[&AccessItem],
) -> String {
    let family = target.family;
    let Some(target) = Target::as_found(target.review, &item.server) else {
        return String::new();
    };
    let target = &target;
    let links = target.links.get(target);
    let whom = also.iter().chain([&item]).map(|i| holder(family, i));
    let below = links.below(whom.collect());
    let mut out: Vec<String> = Vec::new();
    let mut looked = 0;
    for who in below.iter().filter_map(|at| links.rows.get(at)) {
        looked += 1;
        if looked > MAX_AFFECTED || out.len() > SHOWN {
            break;
        }
        let from = reach(target, who);
        for i in target.items() {
            if i.key == item.key
                || i.denied
                || !gives_by_itself(i)
                || is_deny_role(family, i)
                || !restrictions.iter().any(|r| may_overlap(family, i, r))
            {
                continue;
            }
            // SQL Server names a database's owner by login.
            let owns_database = i.kind == AssignmentKind::Ownership
                && i.resource_id
                    .as_deref()
                    .is_some_and(|on| on.starts_with("database:"));
            let at = if family == Family::SqlServer && owns_database {
                (None, format!("server:{}", i.principal_id))
            } else {
                holder(family, i)
            };
            let Some(source) = from.get(&at) else {
                continue;
            };
            let (who, has) = (&who.principal, i.describe());
            let line = match (source.how.as_str(), source.certain) {
                ("", _) => format!("{who} also has {has}"),
                (via, true) => format!("{who} has {has} through {via}"),
                (via, false) => format!("{who} may have {has} through {via}"),
            };
            if !out.contains(&line) {
                out.push(line);
            }
        }
    }
    let more = looked > MAX_AFFECTED || out.len() > SHOWN;
    out.truncate(SHOWN);
    if more {
        out.push("there may be more".to_string());
    }
    if out.is_empty() {
        "The review shows no other access there, but it may not know everything.".to_string()
    } else {
        format!("Other access the review shows there: {}.", out.join("; "))
    }
}

/// A role people made gives nothing by its name; its rights are rows of their own.
fn gives_by_itself(item: &AccessItem) -> bool {
    match item.kind {
        AssignmentKind::Account => false,
        AssignmentKind::RoleMembership => {
            item.entitlement_id.starts_with("db_") || item.entitlement_id.starts_with("server:")
        }
        AssignmentKind::Permission | AssignmentKind::Ownership | AssignmentKind::Attribute => true,
    }
}
