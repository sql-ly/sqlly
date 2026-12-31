//! SQL permissions inside a warehouse, SQL database or SQL analytics
//! endpoint: who holds a database role and which grants and denies exist.
//!
//! These catalog views leave out access that comes from a workspace role or
//! an item permission, and they only list what the signed-in person may see.
//! <https://learn.microsoft.com/en-us/fabric/data-warehouse/sql-granular-permissions>

use super::{RowSet, cell};

/// Rows one read keeps. The query asks for one more, to tell a cut list
/// from a whole one.
pub const GRANT_LIMIT: usize = 5000;

/// Grants and denies, one row each. Fixed database roles are read by
/// [`MEMBERS_SQL`].
pub const GRANTS_SQL: &str = "SELECT TOP (5001) p.name AS principal_name, p.type_desc AS principal_type, d.state_desc AS state, d.permission_name AS permission, d.class_desc AS scope, COALESCE(os.name, s.name) AS schema_name, o.name AS object_name, c.name AS column_name FROM sys.database_permissions AS d INNER JOIN sys.database_principals AS p ON p.principal_id = d.grantee_principal_id LEFT JOIN sys.objects AS o ON d.class = 1 AND o.object_id = d.major_id LEFT JOIN sys.schemas AS os ON os.schema_id = o.schema_id LEFT JOIN sys.schemas AS s ON d.class = 3 AND s.schema_id = d.major_id LEFT JOIN sys.columns AS c ON d.class = 1 AND d.minor_id > 0 AND c.object_id = d.major_id AND c.column_id = d.minor_id ORDER BY p.name, d.permission_name";

pub const MEMBERS_SQL: &str = "SELECT TOP (5001) r.name AS role_name, m.name AS principal_name, m.type_desc AS principal_type FROM sys.database_role_members AS rm INNER JOIN sys.database_principals AS r ON r.principal_id = rm.role_principal_id INNER JOIN sys.database_principals AS m ON m.principal_id = rm.member_principal_id ORDER BY r.name, m.name";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantScope {
    Database,
    Schema(String),
    Object(String),
    Column(String),
    /// A scope this reader does not know, as the server names it.
    Other(String),
}

impl GrantScope {
    /// The scope as SQL people write it, such as `dbo.orders(email)`.
    pub fn label(&self) -> &str {
        match self {
            Self::Database => "DATABASE",
            Self::Schema(s) | Self::Object(s) | Self::Column(s) | Self::Other(s) => s,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlGrant {
    pub principal: String,
    pub principal_type: String,
    pub denied: bool,
    pub permission: String,
    pub scope: GrantScope,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleMember {
    pub role: String,
    pub principal: String,
    pub principal_type: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SqlAccess {
    pub grants: Vec<SqlGrant>,
    pub members: Vec<RoleMember>,
}

fn required(row: &[Option<String>], ix: usize, name: &str) -> Result<String, String> {
    cell(row, ix)
        .map(str::to_string)
        .ok_or_else(|| format!("a row has no {name}"))
}

/// The grants and whether the list is whole.
pub fn parse_grants(rows: &RowSet) -> Result<(Vec<SqlGrant>, bool), String> {
    let principal = rows.column("principal_name")?;
    let kind = rows.column("principal_type")?;
    let state = rows.column("state")?;
    let permission = rows.column("permission")?;
    let scope = rows.column("scope")?;
    let schema = rows.column("schema_name")?;
    let object = rows.column("object_name")?;
    let column = rows.column("column_name")?;
    let grants = rows
        .rows
        .iter()
        .take(GRANT_LIMIT)
        .map(|row| {
            let class = required(row, scope, "scope")?;
            let named = |schema: Option<&str>, name: &str| match schema {
                Some(s) => format!("{s}.{name}"),
                None => name.to_string(),
            };
            let scope = match (class.as_str(), cell(row, schema), cell(row, object)) {
                ("DATABASE", _, _) => GrantScope::Database,
                ("SCHEMA", Some(s), _) => GrantScope::Schema(s.to_string()),
                ("OBJECT_OR_COLUMN", s, Some(o)) => match cell(row, column) {
                    Some(c) => GrantScope::Column(format!("{}({c})", named(s, o))),
                    None => GrantScope::Object(named(s, o)),
                },
                // The object is not visible to the signed-in person, or the
                // class is one this reader does not know.
                _ => GrantScope::Other(class.clone()),
            };
            Ok(SqlGrant {
                principal: required(row, principal, "principal")?,
                principal_type: cell(row, kind).unwrap_or_default().to_string(),
                denied: required(row, state, "state")?.eq_ignore_ascii_case("DENY"),
                permission: required(row, permission, "permission")?,
                scope,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok((grants, rows.rows.len() <= GRANT_LIMIT))
}

pub fn parse_members(rows: &RowSet) -> Result<(Vec<RoleMember>, bool), String> {
    let role = rows.column("role_name")?;
    let principal = rows.column("principal_name")?;
    let kind = rows.column("principal_type")?;
    let members = rows
        .rows
        .iter()
        .take(GRANT_LIMIT)
        .map(|row| {
            Ok(RoleMember {
                role: required(row, role, "role")?,
                principal: required(row, principal, "principal")?,
                principal_type: cell(row, kind).unwrap_or_default().to_string(),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok((members, rows.rows.len() <= GRANT_LIMIT))
}

#[cfg(test)]
pub(crate) fn row_set(columns: &[&str], rows: &[&[&str]]) -> RowSet {
    RowSet {
        columns: columns.iter().map(|c| c.to_string()).collect(),
        rows: rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| (!v.is_empty()).then(|| v.to_string()))
                    .collect()
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLUMNS: [&str; 8] = [
        "principal_name",
        "principal_type",
        "state",
        "permission",
        "scope",
        "schema_name",
        "object_name",
        "column_name",
    ];

    #[test]
    fn scopes_and_denies_are_read() {
        let (grants, whole) = parse_grants(&row_set(
            &COLUMNS,
            &[
                &[
                    "a",
                    "EXTERNAL_USER",
                    "GRANT",
                    "CONNECT",
                    "DATABASE",
                    "",
                    "",
                    "",
                ],
                &[
                    "a",
                    "EXTERNAL_USER",
                    "DENY",
                    "SELECT",
                    "OBJECT_OR_COLUMN",
                    "dbo",
                    "orders",
                    "email",
                ],
                &[
                    "b",
                    "EXTERNAL_GROUP",
                    "GRANT",
                    "SELECT",
                    "SCHEMA",
                    "sales",
                    "",
                    "",
                ],
                &[
                    "b",
                    "EXTERNAL_GROUP",
                    "GRANT",
                    "SELECT",
                    "OBJECT_OR_COLUMN",
                    "",
                    "",
                    "",
                ],
            ],
        ))
        .unwrap();
        assert!(whole);
        assert_eq!(grants[0].scope, GrantScope::Database);
        assert!(grants[1].denied);
        assert_eq!(grants[1].scope.label(), "dbo.orders(email)");
        assert_eq!(grants[2].scope, GrantScope::Schema("sales".into()));
        assert_eq!(
            grants[3].scope,
            GrantScope::Other("OBJECT_OR_COLUMN".into()),
            "a hidden object is not read as the whole database"
        );
    }

    #[test]
    fn a_reply_without_an_expected_column_is_an_error() {
        assert!(parse_grants(&row_set(&["principal_name"], &[])).is_err());
        assert!(parse_members(&row_set(&["role_name"], &[])).is_err());
    }

    #[test]
    fn a_full_page_is_reported_as_cut() {
        let row: &[&str] = &["db_owner", "a", "EXTERNAL_USER"];
        let rows = vec![row; GRANT_LIMIT + 1];
        let (members, whole) = parse_members(&row_set(
            &["role_name", "principal_name", "principal_type"],
            &rows,
        ))
        .unwrap();
        assert_eq!(members.len(), GRANT_LIMIT);
        assert!(!whole);
        assert!(MEMBERS_SQL.contains("TOP (5001)") && GRANTS_SQL.contains("TOP (5001)"));
    }
}
