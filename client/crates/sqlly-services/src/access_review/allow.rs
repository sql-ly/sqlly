//! Which statements of a revoke script have nothing in the review against them, and for all others
//! the reason to be careful.
//!
//! This is a list of what is simple, not of what is dangerous. A step is on it when it has one of
//! the forms in [`form`] and every fact that form depends on was read. When a form is hard to prove
//! harmless, it is not on the list. [`STEPS_RUN`] is off, so the list only sorts the statements and
//! gives the reasons: a person checks and runs all of them.

use super::items::{DATABASE_SCOPE, Family, is_provider_role, is_shipped_principal};
use super::model::*;
use super::restrictions::{another_account_matches, mysql_overlap};
use super::revoke::{
    Target, given_by_role, grantor_name, is_administrator, oracle_grantors, other_grantors,
};
use crate::security_simulator::PrincipalKind;

/// `true` would write the statements on the list so that they run with the script.
pub(super) const STEPS_RUN: bool = false;

/// Rights that only let someone use data, as far as each engine has them.
const SQL_SERVER_RIGHTS: [&str; 6] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "EXECUTE",
    "REFERENCES",
];
const POSTGRES_RIGHTS: [&str; 8] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "TRUNCATE",
    "REFERENCES",
    "EXECUTE",
    "USAGE",
];
const MYSQL_RIGHTS: [&str; 5] = ["SELECT", "INSERT", "UPDATE", "DELETE", "EXECUTE"];
const ORACLE_RIGHTS: [&str; 6] = ["SELECT", "READ", "INSERT", "UPDATE", "DELETE", "EXECUTE"];

/// The forms on the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// One right on one object, schema or database.
    Grant,
    /// Leaving a role somebody made.
    CustomRole,
    /// The account can no longer sign in, and keeps all its rows.
    SwitchOff,
}

/// Why a person has to run this step. Empty only for a form on the list with everything read.
pub(super) fn reasons(target: &Target, item: &AccessItem, statements: &[String]) -> Vec<String> {
    match form(target, item) {
        Err(why) => vec![why],
        Ok(form) => missing_facts(target, item, form, statements),
    }
}

/// The whole list. Each engine says for each kind of row what it is, or why it is not on the list.
fn form(target: &Target, item: &AccessItem) -> Result<Form, String> {
    use AssignmentKind::{Account, Attribute, Ownership, Permission, RoleMembership};
    let no = |why: &str| Err(why.to_string());
    let resource = item.resource_id.as_deref().unwrap_or_default();
    match (target.family, item.kind) {
        (Family::SqlServer, Permission) => {
            if item.database.is_none() {
                return no("This right counts for the whole server.");
            }
            data_right(item, &SQL_SERVER_RIGHTS)?;
            let place = resource == DATABASE_SCOPE
                || resource.starts_with("schema:")
                || is_object(resource);
            if !place || in_schema(resource, &["sys", "information_schema"]) {
                return no(
                    "This is not a right on a table, a view, a procedure, a schema or the database.",
                );
            }
            Ok(Form::Grant)
        }
        (Family::SqlServer, RoleMembership) => {
            let role = item.entitlement_id.to_lowercase();
            if item.database.is_none() || role.starts_with("server:") {
                return no("A server role counts for the whole server.");
            }
            if role.starts_with("db_")
                || role == "public"
                || is_shipped_principal(&item.entitlement_id)
            {
                return no("This role came with SQL Server.");
            }
            Ok(Form::CustomRole)
        }
        (Family::SqlServer, Account) => {
            let Some(login) = item.principal_id.strip_prefix("server:") else {
                return no(
                    "A login without a user here can come in as guest or through a Windows group.",
                );
            };
            if login.contains(['\\', '@']) || item.principal_kind == PrincipalKind::Group {
                return no("Someone from Windows or Entra may still get in through a group.");
            }
            Ok(Form::SwitchOff)
        }
        (Family::Postgres, Permission) => {
            data_right(item, &POSTGRES_RIGHTS)?;
            let place = resource.starts_with("schema:") || is_object(resource);
            if item.database.is_none()
                || !place
                || in_schema(resource, &["pg_catalog", "information_schema"])
            {
                return no("This is not a right on a table, a view, a function or a schema.");
            }
            Ok(Form::Grant)
        }
        (Family::Postgres, RoleMembership) => {
            if is_provider_role(&item.entitlement_id) {
                return no("This role came with the server.");
            }
            Ok(Form::CustomRole)
        }
        (Family::Postgres, Account) => Ok(Form::SwitchOff),
        (Family::MySql, Permission) => {
            data_right(item, &MYSQL_RIGHTS)?;
            let own = [
                "mysql.*",
                "sys.*",
                "performance_schema.*",
                "information_schema.*",
            ];
            if resource == "*.*" || resource.contains(':') || !resource.contains('.') {
                return no("This is not a right on one database or one table.");
            }
            if own.iter().any(|o| mysql_overlap(o, resource)) {
                return no("This may reach a database of the server itself.");
            }
            Ok(Form::Grant)
        }
        (Family::MySql, RoleMembership) => {
            no("With no role active, MySQL may use other grants for the same user name.")
        }
        (Family::MySql, Account) => {
            if another_account_matches(target, item) {
                return no(
                    "Another account with the same user name, or one without a name, may let the same person in.",
                );
            }
            Ok(Form::SwitchOff)
        }
        (Family::Oracle, Permission) => {
            data_right(item, &ORACLE_RIGHTS)?;
            let owner = resource.split_once('.').map_or("", |(owner, _)| owner);
            let shipped = matches!(
                owner,
                "SYS" | "SYSTEM" | "PUBLIC" | "XDB" | "MDSYS" | "CTXSYS"
            ) || target
                .items()
                .any(|i| i.principal_id == owner && i.has_flag(AccountFlag::System));
            if !is_object(resource) || shipped {
                return no("This is not a right on one of your own tables, views or procedures.");
            }
            Ok(Form::Grant)
        }
        (Family::Oracle, RoleMembership) => {
            no("A policy, a package or an application can check who has an Oracle role.")
        }
        (Family::Oracle, Account) => Ok(Form::SwitchOff),
        (Family::SqlServer | Family::Postgres | Family::MySql | Family::Oracle, Ownership) => {
            no("Ownership has to go to someone else.")
        }
        (Family::SqlServer | Family::Postgres | Family::MySql | Family::Oracle, Attribute) => {
            no("Without this attribute, others may be able to take the account over.")
        }
    }
}

fn data_right(item: &AccessItem, known: &[&str]) -> Result<(), String> {
    if known.contains(&item.entitlement_id.as_str()) {
        Ok(())
    } else {
        Err(format!(
            "{} is not one of the plain rights to use data.",
            item.entitlement
        ))
    }
}

/// `sales.orders`, and `sales.total(integer)`. Anything else has a prefix.
fn is_object(resource: &str) -> bool {
    let name = resource.split('(').next().unwrap_or_default();
    name.contains('.') && !name.contains(':')
}

fn in_schema(resource: &str, schemas: &[&str]) -> bool {
    let schema = resource
        .strip_prefix("schema:")
        .or_else(|| resource.split_once('.').map(|(schema, _)| schema))
        .unwrap_or_default();
    schemas.iter().any(|s| s.eq_ignore_ascii_case(schema))
}

/// What keeps a step with the right form from running. Nothing here can make a step run.
fn missing_facts(
    target: &Target,
    item: &AccessItem,
    form: Form,
    statements: &[String],
) -> Vec<String> {
    let mut why = Vec::new();
    let mut no = |stop: bool, text: &str| {
        if stop {
            why.push(text.to_string());
        }
    };
    no(
        target.review.is_older_format(),
        "This review was saved in an older format, which leaves out what else this could change. Collect it again if you can.",
    );
    no(
        !target.is_read(item),
        "This place was not fully read, so something may hold this account back that the review does not show.",
    );
    no(
        !matches!(
            item.principal_kind,
            PrincipalKind::Login | PrincipalKind::DatabaseUser | PrincipalKind::Role
        ) || item.has_flag(AccountFlag::Public)
            || item.has_flag(AccountFlag::DirectoryGroup)
            || item.principal_id.eq_ignore_ascii_case("guest")
            || item.principal.starts_with("''@"),
        "This is not an ordinary account: it can stand for people the review does not name.",
    );
    no(
        is_administrator(target, item),
        "This is a built-in or administrator account.",
    );
    no(
        is_system_database(target.family, item.database.as_deref()),
        "This is a database of the server itself.",
    );
    no(
        item.elevation != Elevation::None,
        "This is a powerful right. Without it, others may be able to change this account.",
    );
    no(
        statements.len() != 1,
        "This takes more than one statement, and it may stop halfway.",
    );
    if has_special_text(target.family, item) {
        no(
            true,
            "A name here has a line break or a character that a command-line tool replaces. Check the statement against the server.",
        );
    }
    match form {
        // Every grant, DENY and membership stays as it is.
        Form::SwitchOff => {}
        Form::Grant | Form::CustomRole => {
            no(
                !item.columns.is_empty(),
                "This right is on single columns, and revoking one can change what other grants reach.",
            );
            no(
                item.can_grant,
                "The account may pass this on, so others may depend on it.",
            );
            no(
                !target.dependents(item).is_empty() || !target.perhaps_losing(item).is_empty(),
                "The account passed this on, and others may lose it as well.",
            );
            no(
                target.items().any(|i| {
                    i.database == item.database
                        && i.grantors.iter().any(|g| g == grantor_name(item))
                }),
                "The account granted or denied something here itself, which may go with this.",
            );
            no(
                form == Form::CustomRole
                    && given_by_role(target, item).iter().any(|i| {
                        i.elevation != Elevation::None || i.kind == AssignmentKind::Attribute
                    }),
                "The role gives a powerful right. Without it, others may be able to change this account.",
            );
            no(
                item.grantors.len() > 1
                    || match target.family {
                        // The step names who granted it.
                        Family::SqlServer => false,
                        Family::Oracle => !oracle_grantors(item).is_empty(),
                        Family::Postgres | Family::MySql => {
                            form == Form::Grant && other_grantors(item).count() > 0
                        }
                    },
                "Someone other than the owner granted this.",
            );
            let named = target.sign_in_roles(item);
            if !named.is_empty() {
                why.push(format!(
                    "Sign-in rules in pg_hba.conf name {}. Outside that role, another rule applies, which may let the account in or ask for less.",
                    named.join(", ")
                ));
            }
            why.extend(target.row_rules(item).in_the_way());
        }
    }
    why
}

fn is_system_database(family: Family, database: Option<&str>) -> bool {
    let own: &[&str] = match family {
        Family::SqlServer => &[
            "master",
            "model",
            "msdb",
            "tempdb",
            "distribution",
            "ssisdb",
        ],
        Family::Postgres => &["postgres", "template0", "template1"],
        // A right there says so itself, and is looked at in `form`.
        Family::MySql | Family::Oracle => &[],
    };
    database.is_some_and(|d| own.iter().any(|o| o.eq_ignore_ascii_case(d)))
}

/// `sqlcmd` and SSMS replace `$(x)` even inside a quoted name, and SQL*Plus does it with `&x`. A
/// line that says GO ends a batch.
fn has_special_text(family: Family, item: &AccessItem) -> bool {
    [
        Some(&item.principal_id),
        Some(&item.entitlement_id),
        item.resource_id.as_ref(),
        item.database.as_ref(),
    ]
    .into_iter()
    .flatten()
    .chain(&item.grantors)
    .any(|name| {
        name.chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            || family == Family::SqlServer && name.contains("$(")
            || family == Family::Oracle && name.contains('&')
    })
}
