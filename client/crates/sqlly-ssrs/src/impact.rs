//! Which reports use a table, column or routine.

use serde::{Deserialize, Serialize};

use crate::error::{Result, SsrsError};
use crate::model::{ItemKind, path_key};
use crate::report::{Inventory, ReportEntry};
use crate::say;
use crate::sqlrefs::{ObjectName, ObjectUse, SqlUsage, Uncertainty, same_object};
use crate::text::Text;

/// What is about to change.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImpactTarget {
    pub object: ObjectName,
    pub column: Option<String>,
    /// What the database says about it. Without this, a report that calls a
    /// procedure can be neither named nor cleared.
    #[serde(default)]
    pub lookup: Option<Lookup>,
}

/// Views and routines of one database, read with [`dependents_query`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lookup {
    pub database: Option<String>,
    /// They use the object, directly or through each other.
    pub through: Vec<ObjectName>,
    /// They, or something they call, cannot be followed: SQL built as a string,
    /// encrypted or CLR code, another database.
    pub unclear: Vec<ObjectName>,
    /// False when the account does not see every dependency.
    pub complete: bool,
}

impl Lookup {
    /// Rows of [`dependents_query`] as text.
    pub fn from_rows(rows: &[Vec<Option<String>>], object: &ObjectName) -> Result<Self> {
        let cell = |row: &[Option<String>], i: usize| row.get(i).cloned().flatten();
        let says = |what: &str| rows.iter().find(|r| cell(r, 0).as_deref() == Some(what));
        if says("missing").is_some() {
            return Err(SsrsError::NotFound {
                path: object.display(),
            });
        }
        let database = says("database").and_then(|r| cell(r, 2));
        let named = |what: &str| {
            rows.iter()
                .filter(|r| cell(r, 0).as_deref() == Some(what))
                .filter_map(|r| {
                    Some(ObjectName {
                        database: database.clone(),
                        schema: cell(r, 1),
                        name: cell(r, 2)?,
                    })
                })
                .collect()
        };
        Ok(Self {
            through: named("uses"),
            unclear: named("unclear"),
            // No answer about the database is no answer at all.
            complete: database.is_some() && says("not allowed").is_none(),
            database,
        })
    }

    /// Whether everything about a view or routine is known. The dependencies
    /// are those of one database.
    fn covers(&self, object: &ObjectName, database: Option<&str>) -> bool {
        let of = object.database.as_deref().or(database);
        self.complete
            && matches!((of, &self.database), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b))
    }
}

/// Best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    Certain,
    Possible,
    /// The report's SQL cannot be read, so it can neither be named nor cleared.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "type")]
pub enum Reason {
    /// The SQL names the object, or the column with its table.
    Named,
    /// `SELECT *` reads every column.
    Star,
    /// The column name appears, but several tables could own it.
    SharedColumnName,
    /// The name appears in SQL that is built at run time.
    FoundInString,
    /// Through a view or routine.
    Through {
        object: String,
    },
    /// The report's database is not known, so it may be another one.
    DatabaseNotKnown,
    /// The object is written without its schema and the target is not in dbo.
    SchemaNotKnown,
    CannotRead {
        why: Uncertainty,
    },
    /// It calls a routine nobody looked into.
    NotLookedUp {
        object: String,
    },
    /// It uses a view or routine whose SQL cannot be followed.
    Unclear {
        object: String,
    },
}

impl Reason {
    pub fn text(&self) -> Text {
        match self {
            Self::Named => say!("reasons.named", "named in the query"),
            Self::Star => say!("reasons.star", "reads every column with SELECT *"),
            Self::SharedColumnName => say!(
                "reasons.shared_column",
                "a column of that name, but several tables could own it"
            ),
            Self::FoundInString => say!(
                "reasons.in_string",
                "the name appears in SQL that is built when it runs"
            ),
            Self::Through { object } => say!(
                "reasons.through",
                "through {object}",
                object = object.as_str()
            ),
            Self::DatabaseNotKnown => {
                say!("reasons.database", "the report's database is not known")
            }
            Self::SchemaNotKnown => say!("reasons.schema", "written without its schema"),
            Self::CannotRead { why } => match why {
                Uncertainty::Expression => say!(
                    "reasons.expression",
                    "the query is an expression the report evaluates"
                ),
                Uncertainty::DynamicSql => say!("reasons.dynamic", "the query runs a string"),
                Uncertainty::NotSql => say!("reasons.not_sql", "the query is not SQL"),
                Uncertainty::Unreadable => {
                    say!("reasons.unreadable", "the definition could not be read")
                }
                Uncertainty::NotParsed => say!(
                    "reasons.not_parsed",
                    "parts of the query could not be understood"
                ),
                Uncertainty::UnknownDialect => say!(
                    "reasons.dialect",
                    "its data source does not say which kind of SQL this is"
                ),
            },
            Self::NotLookedUp { object } => say!(
                "reasons.not_looked_up",
                "calls {object}, and what that uses was not looked up",
                object = object.as_str()
            ),
            Self::Unclear { object } => say!(
                "reasons.unclear",
                "uses {object}, and SQLly cannot follow everything that uses",
                object = object.as_str()
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImpactHit {
    pub path: String,
    pub dataset: String,
    /// The shared dataset the use is in, when the report reaches it that way.
    pub shared_dataset: Option<String>,
    pub confidence: Confidence,
    pub reason: Reason,
}

/// What the current database knows about the object, for
/// [`Lookup::from_rows`]. Columns: what the row says, schema, name.
///
/// SQL Server does not record what a routine builds as a string, and shows
/// dependencies only to accounts that may view definitions, so both are asked
/// about as well, and so are CLR code and whatever leads to another database.
/// An EXEC counts as plain only with a name right behind it: brackets, a
/// variable or a comment there may all run a string. A procedure called without its schema is recorded by name
/// only.
pub fn dependents_query(object: &ObjectName) -> String {
    let quote = |name: &str| format!("[{}]", name.replace(']', "]]"));
    let name = format!(
        "{}.{}",
        quote(object.schema.as_deref().unwrap_or("dbo")),
        quote(&object.name)
    )
    .replace('\'', "''");
    let more = |sure: u8| {
        format!(
            "WHILE @@ROWCOUNT > 0
    INSERT INTO @found (id, sure)
    SELECT DISTINCT u.id, {sure}
    FROM (
        SELECT d.referencing_id AS id
        FROM @found AS f
        JOIN sys.objects AS o ON o.object_id = f.id
        JOIN sys.sql_expression_dependencies AS d ON d.referencing_class = 1
         AND (d.referenced_id = f.id
              OR (d.referenced_id IS NULL AND d.referenced_server_name IS NULL
                  AND d.referenced_entity_name = o.name
                  AND ISNULL(NULLIF(d.referenced_schema_name, N''), SCHEMA_NAME(o.schema_id)) = SCHEMA_NAME(o.schema_id)
                  AND ISNULL(NULLIF(d.referenced_database_name, N''), DB_NAME()) = DB_NAME()))
        UNION ALL
        SELECT s.object_id FROM @found AS f JOIN sys.synonyms AS s ON OBJECT_ID(s.base_object_name) = f.id
    ) AS u
    WHERE NOT EXISTS (SELECT 1 FROM @found AS k WHERE k.id = u.id);"
        )
    };
    let (certain, unclear) = (more(1), more(0));
    format!(
        "SET NOCOUNT ON;
DECLARE @object int = OBJECT_ID(N'{name}');
DECLARE @found TABLE (id int NOT NULL PRIMARY KEY, sure bit NOT NULL);
INSERT INTO @found (id, sure) SELECT @object, 1 WHERE @object IS NOT NULL;
{certain}
INSERT INTO @found (id, sure)
SELECT u.id, 0 FROM (
    SELECT o.object_id AS id FROM sys.objects AS o WHERE o.type IN ('PC', 'FS', 'FT', 'AF')
    UNION
    SELECT s.object_id FROM sys.synonyms AS s
    WHERE PARSENAME(s.base_object_name, 4) IS NOT NULL OR PARSENAME(s.base_object_name, 3) <> DB_NAME()
    UNION
    SELECT d.referencing_id FROM sys.sql_expression_dependencies AS d
    WHERE d.referencing_class = 1
      AND (d.referenced_server_name IS NOT NULL OR NULLIF(d.referenced_database_name, N'') <> DB_NAME())
    UNION
    SELECT m.object_id FROM sys.sql_modules AS m
    CROSS APPLY (SELECT REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(
        m.definition COLLATE Latin1_General_100_BIN2,
        NCHAR(9), N' '), NCHAR(10), N' '), NCHAR(11), N' '), NCHAR(12), N' '), NCHAR(13), N' '),
        NCHAR(160), N' '), NCHAR(12288), N' ') AS sql) AS a
    CROSS APPLY (SELECT REPLACE(REPLACE(REPLACE(a.sql,
        N' ', N' ' + NCHAR(1)), NCHAR(1) + N' ', N''), NCHAR(1), N'') COLLATE Latin1_General_100_CI_AS AS sql) AS b
    WHERE m.definition IS NULL
       OR b.sql LIKE N'%sp[_]execute%' OR b.sql LIKE N'%sp[_]prep%' OR b.sql LIKE N'%sp[_]cursor%'
       OR b.sql LIKE N'%openquery%' OR b.sql LIKE N'%openrowset%' OR b.sql LIKE N'%opendatasource%'
       OR b.sql LIKE N'%[^a-z0-9_@#$]exec[^a-z0-9_@#$ [\"]%' OR b.sql LIKE N'%[^a-z0-9_@#$]execute[^a-z0-9_@#$ [\"]%'
       OR b.sql LIKE N'%[^a-z0-9_@#$]exec [^a-z_#[\"]%' OR b.sql LIKE N'%[^a-z0-9_@#$]execute [^a-z_#[\"]%'
) AS u
WHERE NOT EXISTS (SELECT 1 FROM @found AS k WHERE k.id = u.id);
{unclear}
SELECT CASE f.sure WHEN 1 THEN 'uses' ELSE 'unclear' END AS [what], SCHEMA_NAME(o.schema_id) AS [schema], o.name
FROM @found AS f JOIN sys.objects AS o ON o.object_id = f.id
WHERE o.type IN ('V', 'P', 'FN', 'IF', 'TF', 'SN', 'PC', 'FS', 'FT', 'AF') AND o.object_id <> @object
UNION ALL SELECT 'database', NULL, DB_NAME()
UNION ALL SELECT 'missing', NULL, NULL WHERE @object IS NULL
UNION ALL SELECT 'not allowed', NULL, NULL WHERE ISNULL(HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', 'VIEW DEFINITION'), 0) = 0
ORDER BY 1, 2, 3;"
    )
}

/// Everything there is to say about who uses an object.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Impact {
    pub hits: Vec<ImpactHit>,
    /// Items whose queries this crate does not read.
    pub not_searched: Vec<(String, Text)>,
    /// Reports that read other tables or views while nobody looked up which
    /// of those are views on the object.
    pub maybe_views: Vec<String>,
    pub looked_up: bool,
    /// The database the lookup asked. Reports are matched to it by name, and a
    /// database on another server can have the same one.
    pub looked_up_in: Option<String>,
}

impl Impact {
    /// Whether "nothing uses it" can be said at all.
    pub fn is_clear(&self) -> bool {
        self.hits.is_empty()
            && self.not_searched.is_empty()
            && self.maybe_views.is_empty()
            && self.looked_up
    }
}

pub fn search(inventory: &Inventory, target: &ImpactTarget) -> Impact {
    let hits = find(&inventory.entries, target);
    let mut not_searched: Vec<(String, Text)> = inventory
        .items
        .iter()
        .filter(|i| {
            matches!(
                i.kind,
                ItemKind::PowerBiReport
                    | ItemKind::ExcelWorkbook
                    | ItemKind::Kpi
                    | ItemKind::MobileReport
                    | ItemKind::ReportModel
                    | ItemKind::ReportPart
                    | ItemKind::Unknown
            )
        })
        .map(|i| {
            let why = say!(
                "impact.kind_not_searched",
                "SQLly does not read the queries of this kind: {kind}",
                kind = i.kind
            );
            (i.path.clone(), why)
        })
        .collect();
    let driven = inventory
        .entries
        .iter()
        .filter(|e| e.subscriptions.iter().any(|s| s.data_driven));
    not_searched.extend(driven.map(|e| {
        let why = say!(
            "impact.subscription_not_searched",
            "a data-driven subscription has a query of its own, which SQLly does not read"
        );
        (e.path.clone(), why)
    }));
    not_searched.extend(
        inventory
            .portal_unread
            .iter()
            .map(|why| ("/".to_owned(), why.clone())),
    );
    not_searched.sort_by_key(|(path, _)| path_key(path));
    let looked_up = target.lookup.as_ref().is_some_and(|l| l.complete);
    let covered = |object: &ObjectName, database: Option<&str>| {
        same_object(object, &target.object)
            || target
                .lookup
                .as_ref()
                .is_some_and(|l| l.covers(object, database))
    };
    let maybe_views = inventory
        .entries
        .iter()
        .filter(|e| !hits.iter().any(|h| h.path == e.path))
        .filter(|e| {
            e.datasets.iter().any(|d| {
                d.usage.objects.iter().any(|o| {
                    o.use_kind == ObjectUse::Table && !covered(&o.object, d.database.as_deref())
                })
            })
        })
        .map(|e| e.path.clone())
        .collect();
    Impact {
        hits,
        not_searched,
        maybe_views,
        looked_up,
        looked_up_in: target.lookup.as_ref().and_then(|l| l.database.clone()),
    }
}

/// Searches reports and shared datasets. Results are ordered by confidence,
/// then path. A dataset appears once, with its strongest reason.
fn find(entries: &[ReportEntry], target: &ImpactTarget) -> Vec<ImpactHit> {
    let mut hits: Vec<ImpactHit> = entries
        .iter()
        .flat_map(|entry| {
            entry.datasets.iter().filter_map(|dataset| {
                let (confidence, reason) =
                    judge(&dataset.usage, dataset.database.as_deref(), target)?;
                Some(ImpactHit {
                    path: entry.path.clone(),
                    dataset: dataset.name.clone(),
                    shared_dataset: dataset.shared_path.clone(),
                    confidence,
                    reason,
                })
            })
        })
        .collect();
    hits.sort_by(|a, b| {
        (a.confidence, path_key(&a.path), &a.dataset).cmp(&(
            b.confidence,
            path_key(&b.path),
            &b.dataset,
        ))
    });
    hits
}

fn judge(
    usage: &SqlUsage,
    database: Option<&str>,
    target: &ImpactTarget,
) -> Option<(Confidence, Reason)> {
    let direct = match &target.column {
        None => usage
            .objects
            .iter()
            .filter_map(|reference| {
                let doubt = matches_object(&reference.object, &target.object, database)?;
                Some(grade(reference.certain, doubt, Reason::Named))
            })
            .min_by_key(|(confidence, _)| *confidence),
        Some(column) => usage
            .columns
            .iter()
            .filter_map(|reference| {
                let star = reference.column == "*";
                if !star && reference.column.to_lowercase() != column.to_lowercase() {
                    return None;
                }
                let doubt = reference
                    .owners
                    .iter()
                    .find_map(|owner| matches_object(owner, &target.object, database))?;
                let reason = if star {
                    Reason::Star
                } else if reference.owners.len() > 1 {
                    Reason::SharedColumnName
                } else {
                    Reason::Named
                };
                let certain = reference.certain && !star;
                Some(grade(certain, doubt, reason))
            })
            .min_by_key(|(confidence, _)| *confidence),
    };
    if matches!(direct, Some((Confidence::Certain, _))) {
        return direct;
    }
    let calls = |some: &[ObjectName]| {
        usage.objects.iter().find_map(|reference| {
            some.iter()
                .find(|via| matches_object(&reference.object, via, database).is_some())
                .map(ObjectName::display)
        })
    };
    // A report that calls the view or procedure depends on it for sure, but
    // whether this column or this branch is reached is not known from here.
    let through = target
        .lookup
        .as_ref()
        .and_then(|l| calls(&l.through))
        .map(|object| (Confidence::Possible, Reason::Through { object }));
    let unknown = |reason| (Confidence::Unknown, reason);
    direct
        .or(through)
        .or_else(|| {
            usage
                .uncertain
                .map(|why| unknown(Reason::CannotRead { why }))
        })
        .or_else(|| {
            let unclear = calls(&target.lookup.as_ref()?.unclear)?;
            Some(unknown(Reason::Unclear { object: unclear }))
        })
        .or_else(|| {
            let routine = usage.objects.iter().find(|o| {
                o.use_kind == ObjectUse::Routine
                    && !same_object(&o.object, &target.object)
                    && !target
                        .lookup
                        .as_ref()
                        .is_some_and(|l| l.covers(&o.object, database))
            })?;
            let object = routine.object.display();
            Some(unknown(Reason::NotLookedUp { object }))
        })
}

fn grade(certain: bool, doubt: Option<Reason>, reason: Reason) -> (Confidence, Reason) {
    match (certain, doubt) {
        (true, None) => (Confidence::Certain, reason),
        (true, Some(doubt)) => (Confidence::Possible, doubt),
        (false, _) if reason == Reason::Named => (Confidence::Possible, Reason::FoundInString),
        (false, _) => (Confidence::Possible, reason),
    }
}

/// `None` when they cannot be the same object, otherwise what is still in
/// doubt.
fn matches_object(
    used: &ObjectName,
    target: &ObjectName,
    report_database: Option<&str>,
) -> Option<Option<Reason>> {
    let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
    if !same(&used.name, &target.name) {
        return None;
    }
    let mut doubt = None;
    match (&used.schema, &target.schema) {
        (Some(a), Some(b)) if !same(a, b) => return None,
        (None, Some(b)) if !same(b, "dbo") => doubt = Some(Reason::SchemaNotKnown),
        _ => {}
    }
    if let Some(wanted) = &target.database {
        match used.database.as_deref().or(report_database) {
            Some(actual) if !same(actual, wanted) => return None,
            Some(_) => {}
            None => doubt = Some(Reason::DatabaseNotKnown),
        }
    }
    Some(doubt)
}

/// Objects that are routines in the reports' own SQL, for pick lists.
pub fn known_objects(entries: &[ReportEntry]) -> Vec<(ObjectName, ObjectUse)> {
    let mut all: Vec<(ObjectName, ObjectUse)> = entries
        .iter()
        .flat_map(|e| &e.datasets)
        .flat_map(|d| &d.usage.objects)
        .map(|o| (o.object.clone(), o.use_kind))
        .collect();
    all.sort_by_key(|(o, k)| (o.display().to_lowercase(), *k));
    all.dedup_by(|b, a| a.0.display().to_lowercase() == b.0.display().to_lowercase() && a.1 == b.1);
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_break_out_of_the_dependents_query() {
        let sql = dependents_query(&ObjectName {
            database: None,
            schema: Some("a]b".into()),
            name: "x'; DROP TABLE t; --".into(),
        });
        assert!(sql.contains("OBJECT_ID(N'[a]]b].[x''; DROP TABLE t; --]')"));
    }

    use crate::model::CatalogItem;
    use crate::rdl::CommandType;
    use crate::report::DataSetEntry;
    use crate::sqlrefs::analyze;

    fn entry(path: &str, sql: &str, database: Option<&str>) -> ReportEntry {
        ReportEntry {
            path: path.into(),
            datasets: vec![DataSetEntry {
                name: "Main".into(),
                database: database.map(str::to_owned),
                usage: analyze(sql, CommandType::Text, "SQL"),
                ..DataSetEntry::default()
            }],
            ..ReportEntry::default()
        }
    }

    fn target(object: &str, column: Option<&str>) -> ImpactTarget {
        ImpactTarget {
            object: ObjectName::parse(object).unwrap(),
            column: column.map(str::to_owned),
            lookup: None,
        }
    }

    fn summary(hits: &[ImpactHit]) -> Vec<(&str, Confidence)> {
        hits.iter()
            .map(|h| (h.path.as_str(), h.confidence))
            .collect()
    }

    #[test]
    fn grades_table_uses() {
        let entries = [
            entry("/dyn", "EXEC(@s)", None),
            entry("/yes", "SELECT Id FROM dbo.Orders", None),
            entry("/no", "SELECT Id FROM dbo.OrdersOld -- dbo.Orders", None),
            entry("/expr", "=\"SELECT Id FROM Orders WHERE \" & x", None),
        ];
        let hits = find(&entries, &target("dbo.Orders", None));
        assert_eq!(
            summary(&hits),
            [
                ("/yes", Confidence::Certain),
                ("/expr", Confidence::Possible),
                ("/dyn", Confidence::Unknown)
            ]
        );
    }

    #[test]
    fn nothing_found_is_not_nothing_uses_it() {
        let inventory = Inventory {
            items: vec![
                CatalogItem::new("/bi", ItemKind::PowerBiReport),
                CatalogItem::new("/logo", ItemKind::Resource),
            ],
            entries: vec![
                entry("/calls", "EXEC dbo.GetTotals", Some("Sales")),
                entry("/reads", "SELECT Id FROM dbo.SalesView", Some("Sales")),
            ],
            ..Inventory::default()
        };
        let mut wanted = target("dbo.Orders", None);
        let found = search(&inventory, &wanted);
        assert_eq!(summary(&found.hits), [("/calls", Confidence::Unknown)]);
        assert_eq!(found.maybe_views, ["/reads"]);
        assert_eq!(found.not_searched[0].0, "/bi");
        assert_eq!(found.not_searched.len(), 1);
        assert!(!found.is_clear());
        wanted.lookup = Some(Lookup {
            complete: true,
            database: Some("Sales".into()),
            ..Lookup::default()
        });
        let found = search(&inventory, &wanted);
        assert!(found.hits.is_empty() && found.maybe_views.is_empty());
        assert!(!found.is_clear(), "the Power BI report was not read");
    }

    #[test]
    fn grades_column_uses() {
        let entries = [
            entry("/star", "SELECT * FROM dbo.Orders", None),
            entry(
                "/named",
                "SELECT o.Total FROM dbo.Orders o JOIN dbo.X x ON x.i=o.i",
                None,
            ),
            entry(
                "/other",
                "SELECT x.Total, o.Id FROM dbo.Orders o JOIN dbo.X x ON x.i=o.i",
                None,
            ),
            entry(
                "/both",
                "SELECT Total FROM dbo.Orders o JOIN dbo.X x ON x.i=o.i",
                None,
            ),
            entry("/table-only", "SELECT Id FROM dbo.Orders", None),
        ];
        let hits = find(&entries, &target("dbo.Orders", Some("total")));
        assert_eq!(
            summary(&hits),
            [
                ("/named", Confidence::Certain),
                ("/both", Confidence::Possible),
                ("/star", Confidence::Possible)
            ]
        );
        assert_eq!(hits[1].reason, Reason::SharedColumnName);
        assert_eq!(hits[2].reason, Reason::Star);
    }

    #[test]
    fn databases_and_schemas_decide_the_match() {
        let entries = [
            entry("/same", "SELECT Id FROM dbo.Orders", Some("Sales")),
            entry("/different", "SELECT Id FROM dbo.Orders", Some("Archive")),
            entry("/unknown", "SELECT Id FROM dbo.Orders", None),
            entry(
                "/spelled",
                "SELECT Id FROM Sales.dbo.Orders",
                Some("Archive"),
            ),
            entry("/schema", "SELECT Id FROM hr.Orders", Some("Sales")),
        ];
        let hits = find(&entries, &target("Sales.dbo.Orders", None));
        assert_eq!(
            summary(&hits),
            [
                ("/same", Confidence::Certain),
                ("/spelled", Confidence::Certain),
                ("/unknown", Confidence::Possible)
            ]
        );
        let hits = find(
            &[entry("/x", "SELECT 1 FROM Orders", None)],
            &target("hr.Orders", None),
        );
        assert_eq!(hits[0].reason, Reason::SchemaNotKnown);
    }

    #[test]
    fn finds_reports_through_a_procedure() {
        let mut wanted = target("dbo.Orders", Some("Total"));
        let row = |what: &str, name: Option<&str>| {
            vec![
                Some(what.to_owned()),
                name.map(|_| "dbo".to_owned()),
                name.map(str::to_owned),
            ]
        };
        let database = row("database", Some("Sales"));
        let rows = [
            row("uses", Some("GetTotals")),
            row("unclear", Some("Build")),
            database.clone(),
        ];
        let lookup = Lookup::from_rows(&rows, &wanted.object).unwrap();
        assert!(lookup.complete);
        wanted.lookup = Some(lookup);
        let reason = |sql: &str| {
            find(&[entry("/p", sql, Some("Sales"))], &wanted)
                .pop()
                .map(|h| h.reason)
        };
        assert_eq!(
            reason("EXEC dbo.Build"),
            Some(Reason::Unclear {
                object: "Sales.dbo.Build".into()
            })
        );
        assert_eq!(reason("EXEC dbo.Harmless"), None);
        assert!(reason("EXEC Other.dbo.Harmless").is_some());
        for rows in [vec![], vec![database, row("not allowed", None)]] {
            assert!(!Lookup::from_rows(&rows, &wanted.object).unwrap().complete);
        }
        assert!(Lookup::from_rows(&[row("missing", None)], &wanted.object).is_err());
        // A database on another server can have the same name, so say which was asked.
        let asked = search(&Inventory::default(), &wanted);
        assert_eq!(asked.looked_up_in.as_deref(), Some("Sales"));
        let hits = find(&[entry("/p", "EXEC dbo.GetTotals", None)], &wanted);
        assert_eq!(
            hits[0].reason,
            Reason::Through {
                object: "Sales.dbo.GetTotals".into()
            }
        );
    }
}
