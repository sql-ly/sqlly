//! "These results may be restricted": what says that rows, columns or
//! values may be held back from a reader.
//!
//! Row filters drop rows without an error, so a short result looks whole.
//! Evidence comes from OneLake roles (REST) and from the SQL endpoint's
//! catalog views. Finding none proves nothing: the views list only what the
//! reader may see, and a restricted reader is often not allowed to see the
//! rule that restricts them. [`Verdict::NothingFound`] says so by carrying
//! what was not checked.
//!
//! <https://learn.microsoft.com/en-us/fabric/onelake/security/table-column-row-security>
//! <https://learn.microsoft.com/en-us/fabric/data-warehouse/row-level-security>

use serde_json::Value;

use super::security::{ItemReads, Layer};
use super::{RowSet, cell, flag};
use crate::access::{DataAccessRole, parse_data_access_roles_page};
use crate::rest::{ApiError, Page, json_str, non_empty};

/// A row or column rule of one OneLake role on one table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRule {
    pub table: String,
    pub kind: TableRuleKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableRuleKind {
    /// Holds the row filter as written.
    Rows(String),
    /// The columns the role may read; the others are held back.
    Columns(Vec<String>),
}

/// The data access roles, each with its row and column rules.
pub fn parse_roles_with_rules(
    body: &str,
) -> Result<Page<(DataAccessRole, Vec<TableRule>)>, ApiError> {
    let page = parse_data_access_roles_page(body)?;
    let root: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("roles are not JSON: {e}")))?;
    let rules = root
        .get("value")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(role_rules);
    Ok(Page {
        items: page.items.into_iter().zip(rules).collect(),
        continuation_token: page.continuation_token,
        continuation_uri: page.continuation_uri,
    })
}

fn role_rules(role: &Value) -> Vec<TableRule> {
    let list = |v: Option<&Value>| -> Vec<Value> {
        v.and_then(Value::as_array).cloned().unwrap_or_default()
    };
    let mut out = Vec::new();
    for rule in list(role.get("decisionRules")) {
        let Some(constraints) = rule.get("constraints") else {
            continue;
        };
        for row in list(constraints.get("rows")) {
            out.push(TableRule {
                table: json_str(&row, "tablePath").unwrap_or_default(),
                kind: TableRuleKind::Rows(json_str(&row, "value").unwrap_or_default()),
            });
        }
        for column in list(constraints.get("columns")) {
            let names: Vec<String> = list(column.get("columnNames"))
                .iter()
                .filter_map(|c| c.as_str().map(str::to_string))
                .collect();
            // `*` lets the role read every column.
            if names.iter().any(|n| n == "*") {
                continue;
            }
            out.push(TableRule {
                table: json_str(&column, "tablePath").unwrap_or_default(),
                kind: TableRuleKind::Columns(names),
            });
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EvidenceKind {
    /// A row filter: missing rows, no error.
    RowFilter,
    /// Only some columns are readable.
    ColumnRule,
    /// Values are replaced by a mask.
    MaskedColumn,
    /// OneLake roles are mapped into this database, which happens when it
    /// uses each reader's own OneLake access.
    OneLakeRoleInSql,
}

/// Where a piece of evidence was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Basis {
    OneLakeRoles,
    SqlCatalog,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub kind: EvidenceKind,
    pub basis: Basis,
    /// `schema.table` where known.
    pub table: Option<String>,
    /// The policy, role, column or mask involved.
    pub detail: String,
}

/// The catalog reads, each a statement of its own: one that the endpoint
/// does not support must not take the others down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SqlProbe {
    RowPolicies,
    Masks,
    ColumnPermissions,
    OneLakeRoles,
}

/// `active` of the row that says policies may exist unseen.
const HIDDEN: &str = "-1";

/// Rows one probe reads.
const PROBE_LIMIT: usize = 500;

impl SqlProbe {
    pub const ALL: [SqlProbe; 4] = [
        Self::RowPolicies,
        Self::Masks,
        Self::ColumnPermissions,
        Self::OneLakeRoles,
    ];

    pub fn sql(self) -> &'static str {
        match self {
            Self::RowPolicies => {
                // Without one of these permissions the view leaves policies
                // out, and the reader they restrict seldom has one. An extra
                // row says so (`HIDDEN`), as an empty reply would not.
                "SELECT TOP (501) x.schema_name, x.object_name, x.detail, x.active FROM (SELECT s.name AS schema_name, o.name AS object_name, p.name AS detail, 1 AS active FROM sys.security_policies AS p INNER JOIN sys.security_predicates AS r ON r.object_id = p.object_id INNER JOIN sys.objects AS o ON o.object_id = r.target_object_id INNER JOIN sys.schemas AS s ON s.schema_id = o.schema_id WHERE r.predicate_type_desc = 'FILTER' AND p.is_enabled = 1 UNION ALL SELECT NULL, NULL, NULL, -1 WHERE NOT EXISTS (SELECT 1 FROM sys.fn_my_permissions(NULL, 'DATABASE') WHERE permission_name IN ('CONTROL', 'VIEW DEFINITION', 'ALTER ANY SECURITY POLICY'))) AS x ORDER BY x.active, x.schema_name, x.object_name"
            }
            Self::Masks => {
                "SELECT TOP (501) s.name AS schema_name, o.name AS object_name, c.name AS detail, 1 AS active FROM sys.masked_columns AS c INNER JOIN sys.objects AS o ON o.object_id = c.object_id INNER JOIN sys.schemas AS s ON s.schema_id = o.schema_id WHERE c.is_masked = 1 ORDER BY s.name, o.name"
            }
            Self::ColumnPermissions => {
                "SELECT DISTINCT TOP (501) s.name AS schema_name, o.name AS object_name, c.name AS detail, 1 AS active FROM sys.database_permissions AS d INNER JOIN sys.objects AS o ON o.object_id = d.major_id INNER JOIN sys.schemas AS s ON s.schema_id = o.schema_id INNER JOIN sys.columns AS c ON c.object_id = d.major_id AND c.column_id = d.minor_id WHERE d.class = 1 AND d.minor_id > 0 AND d.permission_name = 'SELECT' ORDER BY s.name, o.name, c.name"
            }
            Self::OneLakeRoles => {
                "SELECT TOP (501) CAST(NULL AS varchar(1)) AS schema_name, CAST(NULL AS varchar(1)) AS object_name, name AS detail, 1 AS active FROM sys.database_principals WHERE type = 'R' AND name LIKE 'OLS[_]%' ORDER BY name"
            }
        }
    }

    fn kind(self) -> EvidenceKind {
        match self {
            Self::RowPolicies => EvidenceKind::RowFilter,
            Self::Masks => EvidenceKind::MaskedColumn,
            Self::ColumnPermissions => EvidenceKind::ColumnRule,
            Self::OneLakeRoles => EvidenceKind::OneLakeRoleInSql,
        }
    }

    pub fn parse(self, rows: &RowSet) -> Result<Vec<Evidence>, String> {
        let schema = rows.column("schema_name")?;
        let object = rows.column("object_name")?;
        let detail = rows.column("detail")?;
        let active = rows.column("active")?;
        let mut out: Vec<Evidence> = Vec::new();
        let mut hidden = false;
        for row in rows.rows.iter().take(PROBE_LIMIT) {
            hidden |= cell(row, active) == Some(HIDDEN);
            // A disabled policy filters nothing.
            if !flag(cell(row, active)) {
                continue;
            }
            let e = Evidence {
                kind: self.kind(),
                basis: Basis::SqlCatalog,
                table: cell(row, object).map(|o| match cell(row, schema) {
                    Some(s) => format!("{s}.{o}"),
                    None => o.to_string(),
                }),
                detail: cell(row, detail).unwrap_or_default().to_string(),
            };
            if !out.contains(&e) {
                out.push(e);
            }
        }
        if hidden && out.is_empty() {
            return Err("this account may not see row filters, so one can apply unseen".into());
        }
        Ok(out)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CheckKind {
    OneLakeRoles,
    Sql(SqlProbe),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckState {
    Read,
    /// The server's or service's answer, as text.
    Failed(String),
    NotRead,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestrictionReport {
    pub evidence: Vec<Evidence>,
    pub checks: Vec<(CheckKind, CheckState)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Something that can hold data back was found.
    MayBeRestricted,
    /// Nothing was found in what could be read. Not proof of full results.
    NothingFound { unchecked: usize },
    /// No check gave an answer, or one that looks for row filters did not:
    /// a filter is the one restriction a result never hints at.
    NotChecked,
}

impl RestrictionReport {
    pub fn add_sql(&mut self, probe: SqlProbe, reply: Result<RowSet, String>) {
        let state = match reply.and_then(|rows| probe.parse(&rows)) {
            Ok(evidence) => {
                self.evidence.extend(evidence);
                CheckState::Read
            }
            Err(e) => CheckState::Failed(e),
        };
        self.checks.push((CheckKind::Sql(probe), state));
    }

    /// Adds what an item's OneLake roles say. Nothing is added for an item
    /// without such roles.
    pub fn add_onelake(&mut self, reads: &ItemReads) {
        let state = match &reads.onelake {
            Layer::NotApplicable => return,
            Layer::NotRead => CheckState::NotRead,
            Layer::Failed(f) => CheckState::Failed(f.message.clone()),
            Layer::Ready { value, complete } => {
                for (role, rules) in value {
                    self.evidence.extend(rules.iter().map(|r| Evidence {
                        kind: match r.kind {
                            TableRuleKind::Rows(_) => EvidenceKind::RowFilter,
                            TableRuleKind::Columns(_) => EvidenceKind::ColumnRule,
                        },
                        basis: Basis::OneLakeRoles,
                        table: non_empty(Some(table_from_path(&r.table))),
                        detail: role.name.clone(),
                    }));
                    // A rule shape this reader does not know still counts.
                    if role.constrained && rules.is_empty() {
                        self.evidence.push(Evidence {
                            kind: EvidenceKind::RowFilter,
                            basis: Basis::OneLakeRoles,
                            table: None,
                            detail: role.name.clone(),
                        });
                    }
                }
                if *complete {
                    CheckState::Read
                } else {
                    CheckState::NotRead
                }
            }
        };
        self.checks.push((CheckKind::OneLakeRoles, state));
    }

    /// For a caller that does not ask the SQL endpoint: says so for each
    /// check an item with one would get.
    pub fn add_sql_not_read(&mut self, reads: &ItemReads) {
        if reads.sql != Layer::NotApplicable {
            self.checks
                .extend(SqlProbe::ALL.map(|p| (CheckKind::Sql(p), CheckState::NotRead)));
        }
    }

    pub fn verdict(&self) -> Verdict {
        if !self.evidence.is_empty() {
            return Verdict::MayBeRestricted;
        }
        let unchecked = self
            .checks
            .iter()
            .filter(|(_, s)| *s != CheckState::Read)
            .count();
        let row_filters_unread = self.checks.iter().any(|(kind, state)| {
            matches!(
                kind,
                CheckKind::Sql(SqlProbe::RowPolicies | SqlProbe::OneLakeRoles)
            ) && *state != CheckState::Read
        });
        if row_filters_unread || unchecked == self.checks.len() {
            Verdict::NotChecked
        } else {
            Verdict::NothingFound { unchecked }
        }
    }

    /// Evidence about tables that `sql` names. The rest can still matter:
    /// a view reads tables its caller never names.
    pub fn named_in<'a>(&'a self, sql: &str) -> Vec<&'a Evidence> {
        let words: std::collections::HashSet<String> = sql
            .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '@')))
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        self.evidence
            .iter()
            .filter(|e| {
                e.table.as_deref().is_some_and(|t| {
                    let name = t.rsplit('.').next().unwrap_or(t).to_lowercase();
                    words.contains(&name)
                        || (name.contains(' ') && {
                            let sql = sql.to_lowercase();
                            sql.contains(&name)
                        })
                })
            })
            .collect()
    }
}

/// `/Tables/dbo/orders` as `dbo.orders`; `/Tables/orders` as `orders`.
fn table_from_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    match parts.split_first() {
        Some((first, rest)) if first.eq_ignore_ascii_case("Tables") && !rest.is_empty() => {
            rest.join(".")
        }
        _ => parts.join("."),
    }
}

#[cfg(test)]
mod tests {
    use super::super::sql_grants::row_set;
    use super::*;

    const COLUMNS: [&str; 4] = ["schema_name", "object_name", "detail", "active"];

    /// The shape of the reference's example reply.
    const ROLES: &str = r#"{"value":[{"name":"Regional","decisionRules":[{"effect":"Permit",
        "permission":[{"attributeName":"Path","attributeValueIncludedIn":["*"]}],
        "constraints":{
          "columns":[{"tablePath":"/Tables/industrytable","columnNames":["Industry"],"columnEffect":"Permit","columnAction":["Read"]},
                     {"tablePath":"/Tables/open","columnNames":["*"],"columnEffect":"Permit","columnAction":["Read"]}],
          "rows":[{"tablePath":"/Tables/dbo/orders","value":"select * from orders where region = 'EU'"}]}}]},
        {"name":"Plain","decisionRules":[]}]}"#;

    #[test]
    fn role_rules_stay_with_their_role() {
        let page = parse_roles_with_rules(ROLES).unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].1.len(), 2, "every column is not a rule");
        assert!(page.items[0].0.constrained);
        assert!(page.items[1].1.is_empty());
        assert_eq!(table_from_path(&page.items[0].1[0].table), "dbo.orders");
    }

    #[test]
    fn nothing_found_is_never_a_clean_bill() {
        let mut r = RestrictionReport::default();
        assert_eq!(r.verdict(), Verdict::NotChecked);
        r.add_sql(SqlProbe::Masks, Err("denied".into()));
        assert_eq!(r.verdict(), Verdict::NotChecked);
        r.add_sql(SqlProbe::RowPolicies, Ok(row_set(&COLUMNS, &[])));
        assert_eq!(r.verdict(), Verdict::NothingFound { unchecked: 1 });
    }

    #[test]
    fn row_filters_that_could_not_be_read_are_not_nothing_found() {
        for probe in [SqlProbe::RowPolicies, SqlProbe::OneLakeRoles] {
            let mut r = RestrictionReport::default();
            r.add_sql(SqlProbe::Masks, Ok(row_set(&COLUMNS, &[])));
            r.add_sql(probe, Err("denied".into()));
            assert_eq!(r.verdict(), Verdict::NotChecked, "{probe:?}");
        }
    }

    #[test]
    fn a_reader_who_may_not_see_policies_is_told_so() {
        let hidden: &[&str] = &["", "", "", "-1"];
        let mut r = RestrictionReport::default();
        r.add_sql(SqlProbe::Masks, Ok(row_set(&COLUMNS, &[])));
        r.add_sql(SqlProbe::RowPolicies, Ok(row_set(&COLUMNS, &[hidden])));
        assert_eq!(r.verdict(), Verdict::NotChecked);
        let seen: &[&str] = &["dbo", "orders", "RegionFilter", "1"];
        let found = SqlProbe::RowPolicies.parse(&row_set(&COLUMNS, &[hidden, seen]));
        assert_eq!(found.unwrap().len(), 1);
        assert!(SqlProbe::RowPolicies.sql().contains("fn_my_permissions"));
    }

    #[test]
    fn a_disabled_policy_is_not_evidence() {
        let mut r = RestrictionReport::default();
        r.add_sql(
            SqlProbe::RowPolicies,
            Ok(row_set(
                &COLUMNS,
                &[
                    &["dbo", "orders", "RegionFilter", "true"],
                    &["dbo", "orders", "RegionFilter", "1"],
                    &["dbo", "old", "Off", "0"],
                ],
            )),
        );
        assert_eq!(r.evidence.len(), 1);
        assert_eq!(r.verdict(), Verdict::MayBeRestricted);
        assert_eq!(r.named_in("select * from [dbo].[Orders]").len(), 1);
        assert!(r.named_in("select * from order_lines").is_empty());
    }

    #[test]
    fn sql_rules_nobody_asked_for_are_named() {
        let mut reads = ItemReads {
            item: crate::model::Item {
                key: crate::model::ResourceKey {
                    workspace_id: "w".into(),
                    item_id: "i".into(),
                },
                item_type: crate::model::ItemType::Lakehouse,
                display_name: "Gold".into(),
                description: None,
                folder_id: None,
            },
            workspace_name: "W".into(),
            roles: Layer::NotRead,
            shares: Layer::NotRead,
            onelake: Layer::Ready {
                value: Vec::new(),
                complete: true,
            },
            sql: Layer::NotRead,
            source: crate::model::FactSource::FabricRest,
            observed_at: chrono::DateTime::UNIX_EPOCH,
        };
        let report = |reads: &ItemReads| {
            let mut r = RestrictionReport::default();
            r.add_onelake(reads);
            r.add_sql_not_read(reads);
            r
        };
        let r = report(&reads);
        assert_eq!(r.checks.len(), 1 + SqlProbe::ALL.len());
        assert_eq!(r.verdict(), Verdict::NotChecked);
        let notes = super::super::export::restriction_sheet(&r).notes;
        assert!(notes[0].starts_with("Not everything"), "{}", notes[0]);
        assert!(notes.contains(&"SQL row filters: not checked.".to_string()));
        reads.sql = Layer::NotApplicable;
        assert_eq!(report(&reads).checks.len(), 1);
    }

    #[test]
    fn a_reply_of_the_wrong_shape_counts_as_unread() {
        let mut r = RestrictionReport::default();
        r.add_sql(SqlProbe::Masks, Ok(row_set(&["x"], &[])));
        assert!(matches!(r.checks[0].1, CheckState::Failed(_)));
    }
}
