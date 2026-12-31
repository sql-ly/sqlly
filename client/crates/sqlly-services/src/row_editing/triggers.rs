//! Changing rows of SQL Server tables that have triggers. A trigger adds its
//! own row counts and result sets to the answer, and the server takes no
//! `OUTPUT` without `INTO` for such a table.

use sqlly_core::{CellValue, MaterializedResultSet, SqlParam, StudioResult};
use sqlly_engines::tds::{TdsClient, execute_params_on_client, query_rows_on_client};

use super::errors::{insert_not_saved, insert_replaced};
use super::sql::{InsertForm, build_insert_sql, build_insert_sql_as, push_predicate, quote_ident};
use super::staged::StagedOp;
use super::types::{InsertRowRequest, TableTarget};

/// The columns of `@P1`, but only if the table has a trigger or an index that
/// skips duplicate rows without an error. `in_key` marks the primary key or
/// else the shortest unique index without nullable columns.
///
/// `OBJECTPROPERTY` answers every login that may use the table; `sys.triggers`
/// is empty for one without rights to the definition. It counts disabled
/// triggers too, which does no harm. It says nothing about views, though.
///
/// `may_replace` is whether an INSTEAD OF trigger may run in place of an
/// INSERT, also if the login cannot see what kind of trigger it is.
const TRIGGER_COLUMNS_SQL: &str = "\
SELECT c.name, COALESCE(TYPE_NAME(c.system_type_id), t.name) AS type_name, \
CASE WHEN t.is_assembly_type = 1 AND t.is_user_defined = 1 THEN SCHEMA_NAME(t.schema_id) END AS type_schema, \
CONVERT(int, c.max_length) AS max_length, CONVERT(int, c.precision) AS precision, \
CONVERT(int, c.scale) AS scale, c.collation_name, \
CONVERT(int, CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns ic \
WHERE ic.object_id = c.object_id AND ic.column_id = c.column_id AND ic.is_included_column = 0 AND ic.key_ordinal > 0 \
AND ic.index_id = (SELECT TOP (1) i.index_id FROM sys.indexes i \
WHERE i.object_id = c.object_id AND i.is_unique = 1 AND i.has_filter = 0 \
AND i.is_disabled = 0 AND i.is_hypothetical = 0 \
AND NOT EXISTS (SELECT 1 FROM sys.index_columns kc \
JOIN sys.columns k ON k.object_id = kc.object_id AND k.column_id = kc.column_id \
WHERE kc.object_id = i.object_id AND kc.index_id = i.index_id AND kc.is_included_column = 0 AND k.is_nullable = 1) \
ORDER BY i.is_primary_key DESC, (SELECT COUNT(*) FROM sys.index_columns n \
WHERE n.object_id = i.object_id AND n.index_id = i.index_id AND n.is_included_column = 0), i.index_id)) \
THEN 1 ELSE 0 END) AS in_key, CONVERT(int, c.is_identity) AS is_identity, \
CONVERT(int, CASE WHEN EXISTS (SELECT 1 FROM sys.triggers tr JOIN sys.trigger_events te ON te.object_id = tr.object_id \
WHERE tr.parent_id = c.object_id AND te.type = 1 AND tr.is_instead_of_trigger = 1 AND tr.is_disabled = 0) \
OR (OBJECTPROPERTY(c.object_id, 'TableHasInsertTrigger') = 1 \
AND NOT EXISTS (SELECT 1 FROM sys.triggers tr JOIN sys.trigger_events te ON te.object_id = tr.object_id \
WHERE tr.parent_id = c.object_id AND te.type = 1)) \
THEN 1 ELSE 0 END) AS may_replace \
FROM sys.columns c \
LEFT JOIN sys.types t ON t.user_type_id = c.user_type_id \
WHERE c.object_id = OBJECT_ID(@P1) \
AND (EXISTS (SELECT 1 FROM sys.indexes d WHERE d.object_id = c.object_id AND d.ignore_dup_key = 1) \
OR EXISTS (SELECT 1 FROM sys.triggers v WHERE v.parent_id = c.object_id) \
OR 1 IN (OBJECTPROPERTY(c.object_id, 'TableHasInsertTrigger'), \
OBJECTPROPERTY(c.object_id, 'TableHasUpdateTrigger'), \
OBJECTPROPERTY(c.object_id, 'TableHasDeleteTrigger'))) \
ORDER BY c.column_id;";

/// A column as a table variable declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeptColumn {
    name: String,
    declared: String,
    in_key: bool,
    identity: bool,
    /// The same for every column of a table.
    may_replace: bool,
}

/// The columns of `target` if a new row has to be checked, else nothing.
pub(crate) async fn trigger_columns(
    client: &mut TdsClient,
    counts: RowCounts,
    target: &TableTarget,
) -> StudioResult<Vec<KeptColumn>> {
    if counts == RowCounts::OfAnswer {
        return Ok(Vec::new());
    }
    let table = [SqlParam::String(target.quoted())];
    let sets = query_rows_on_client(client, TRIGGER_COLUMNS_SQL, &table).await?;
    let rows = sets.into_iter().next().unwrap_or_default().rows;
    Ok(rows.iter().filter_map(|row| kept_column(row)).collect())
}

fn kept_column(row: &[CellValue]) -> Option<KeptColumn> {
    let text = |at: usize| match row.get(at) {
        Some(CellValue::String(text)) => Some(text.as_str()),
        _ => None,
    };
    let number = |at: usize| match row.get(at) {
        Some(CellValue::I64(number)) => *number,
        _ => 0,
    };
    let (name, kind) = (text(0)?, text(1)?);
    let (bytes, precision, scale) = (number(3), number(4), number(5));
    let sized = |size: i64| match size {
        -1 => format!("{kind}(max)"),
        size => format!("{kind}({size})"),
    };
    let mut declared = match (text(2), kind) {
        (Some(schema), _) => format!("{}.{}", quote_ident(schema), quote_ident(kind)),
        (_, "char" | "varchar" | "binary" | "varbinary") => sized(bytes),
        (_, "nchar" | "nvarchar") => sized(if bytes < 0 { bytes } else { bytes / 2 }),
        (_, "decimal" | "numeric") => format!("{kind}({precision}, {scale})"),
        (_, "float") => sized(precision),
        (_, "time" | "datetime2" | "datetimeoffset") => sized(scale),
        // Eight bytes of header, then four for each dimension.
        (_, "vector") => sized((bytes - 8) / 4),
        // Nothing can be written to a column of this type.
        (_, "timestamp" | "rowversion") => "binary(8)".into(),
        (_, "text") => "varchar(max)".into(),
        (_, "ntext") => "nvarchar(max)".into(),
        (_, "image") => "varbinary(max)".into(),
        _ => kind.to_owned(),
    };
    if let Some(collation) = text(6) {
        declared.push_str(" COLLATE ");
        declared.push_str(collation);
    }
    Some(KeptColumn {
        name: name.to_owned(),
        declared,
        in_key: number(7) == 1,
        identity: number(8) == 1,
        may_replace: number(9) == 1,
    })
}

/// Inserts the row once and answers with it. With a key, the row is read back
/// from the table, so it shows what the triggers made of it.
///
/// It answers with no row if nothing was inserted: the row was a duplicate
/// that the table skips, or a trigger that ran in place of the INSERT did not
/// add it. `None` if that could not be told.
pub(crate) fn insert_with_triggers_sql(
    request: &InsertRowRequest,
    columns: &[KeptColumn],
) -> Option<(String, Vec<SqlParam>)> {
    let mut kept: Vec<&KeptColumn> = columns.iter().filter(|c| c.in_key).collect();
    let by_key = !kept.is_empty();
    if !by_key {
        kept = columns.iter().collect();
    }
    let list = |each: &dyn Fn(&KeptColumn) -> String, between: &str| {
        let parts: Vec<String> = kept.iter().map(|c| each(c)).collect();
        parts.join(between)
    };
    let names = list(&|c| quote_ident(&c.name), ", ");
    let declared = list(
        &|c| format!("{} {}", quote_ident(&c.name), c.declared),
        ", ",
    );
    let inserted = list(&|c| format!("INSERTED.{}", quote_ident(&c.name)), ", ");
    let into = format!("OUTPUT {inserted} INTO @sqlly_new ({names})");
    let (insert, mut params) = build_insert_sql_as(request, InsertForm::Output(&into));
    let table = request.target.quoted();
    let given = |column: &KeptColumn| {
        let mut values = request.values.iter();
        let value = values.find(|(name, _)| name.eq_ignore_ascii_case(&column.name));
        value.filter(|(_, value)| !matches!(value, CellValue::Null))
    };
    let missing: Vec<&&KeptColumn> = kept.iter().filter(|c| given(c).is_none()).collect();
    // A row that was there before is not the new one.
    let (mut before, mut after) = (String::new(), "");
    if by_key && missing.is_empty() {
        let mut same = Vec::new();
        for (name, value) in kept.iter().filter_map(|c| given(c)) {
            push_predicate(&mut same, &mut params, name, value);
        }
        before = format!(
            "DECLARE @sqlly_before int = (SELECT COUNT(*) FROM {table} WITH (HOLDLOCK) WHERE {}); ",
            same.join(" AND ")
        );
        after = "IF @sqlly_before > 0 SET @sqlly_rows = 0; ";
    } else if missing.iter().any(|c| c.identity) {
        // Only the INSERT itself counts here, not the ones of a trigger.
        after = "IF SCOPE_IDENTITY() IS NULL SET @sqlly_rows = 0; ";
    } else if kept[0].may_replace
        && !(by_key && missing.iter().any(|c| c.declared == "uniqueidentifier"))
    {
        return None;
    }
    let read = if by_key {
        let same = |c: &KeptColumn| {
            let name = quote_ident(&c.name);
            format!("t.{name} = n.{name}")
        };
        let on = list(&same, " AND ");
        format!("SELECT t.* FROM {table} AS t JOIN @sqlly_new AS n ON {on} WHERE @sqlly_rows = 1")
    } else {
        format!("SELECT {names} FROM @sqlly_new WHERE @sqlly_rows = 1")
    };
    let sql = format!(
        "SET NOCOUNT ON; DECLARE @sqlly_new TABLE ({declared}); DECLARE @sqlly_rows int; {before}\
         {insert}; SET @sqlly_rows = @@ROWCOUNT; {after}{read};"
    );
    Some((sql, params))
}

/// Inserts one row and returns it. `columns` is what [`trigger_columns`] found.
pub(crate) async fn insert_on(
    client: &mut TdsClient,
    request: &InsertRowRequest,
    columns: &[KeptColumn],
) -> StudioResult<MaterializedResultSet> {
    let (sql, params) = if columns.is_empty() {
        build_insert_sql(request)
    } else {
        insert_with_triggers_sql(request, columns).ok_or_else(insert_replaced)?
    };
    let mut sets = query_rows_on_client(client, &sql, &params).await?;
    // Result sets of a trigger come before this one.
    let set = sets.pop().unwrap_or_default();
    if set.rows.is_empty() && !columns.is_empty() {
        return Err(insert_not_saved());
    }
    Ok(set)
}

/// What [`trigger_columns`] finds for each of `ops`; nothing for one that is
/// not an insert. Refuses a new row that could not be checked, so call it
/// before the first statement runs.
pub(crate) async fn batch_columns(
    client: &mut TdsClient,
    counts: RowCounts,
    ops: &[&StagedOp],
) -> StudioResult<Vec<Vec<KeptColumn>>> {
    let mut tables: Vec<(&TableTarget, Vec<KeptColumn>)> = Vec::new();
    let mut found = Vec::new();
    for op in ops {
        let StagedOp::Insert(request) = op else {
            found.push(Vec::new());
            continue;
        };
        let known = tables.iter().find(|(table, _)| **table == request.target);
        let columns = match known {
            Some((_, columns)) => columns.clone(),
            None => {
                let columns = trigger_columns(client, counts, &request.target).await?;
                tables.push((&request.target, columns.clone()));
                columns
            }
        };
        if !columns.is_empty() && insert_with_triggers_sql(request, &columns).is_none() {
            return Err(insert_replaced());
        }
        found.push(columns);
    }
    Ok(found)
}

/// How a server tells how many rows a statement changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowCounts {
    /// `@@ROWCOUNT`, which leaves out what triggers changed.
    OfStatement,
    /// Only the counts in its answer: a Synapse pool (6) and the Fabric
    /// warehouse (11). They have no triggers.
    OfAnswer,
}

pub(crate) async fn row_counts(client: &mut TdsClient) -> StudioResult<RowCounts> {
    let sql = "SELECT CONVERT(int, SERVERPROPERTY('EngineEdition'))";
    let sets = query_rows_on_client(client, sql, &[]).await?;
    Ok(match own_count(&sets) {
        6 | 11 => RowCounts::OfAnswer,
        _ => RowCounts::OfStatement,
    })
}

/// Runs one change and returns how many rows it changed itself: the server's
/// row counts would include what triggers changed elsewhere.
pub(crate) async fn change_on(
    client: &mut TdsClient,
    counts: RowCounts,
    sql: &str,
    params: &[SqlParam],
) -> StudioResult<u64> {
    if counts == RowCounts::OfAnswer {
        return execute_params_on_client(client, sql, params).await;
    }
    let sql = format!("SET NOCOUNT ON; {sql}; SELECT @@ROWCOUNT;");
    let sets = query_rows_on_client(client, &sql, params).await?;
    Ok(own_count(&sets))
}

fn own_count(sets: &[MaterializedResultSet]) -> u64 {
    let cell = sets.last().and_then(|set| set.rows.first()?.first());
    match cell {
        Some(CellValue::I64(count)) => u64::try_from(*count).unwrap_or(0),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use sqlly_engines::tds::test_server::connected;

    use super::*;

    fn text(text: &str) -> CellValue {
        CellValue::String(text.into())
    }

    /// A row of [`TRIGGER_COLUMNS_SQL`].
    fn column(name: &str, kind: &str, [bytes, precision, scale]: [i64; 3]) -> Vec<CellValue> {
        let mut row = vec![text(name), text(kind), CellValue::Null];
        row.extend([bytes, precision, scale].map(CellValue::I64));
        row.push(CellValue::Null);
        row.extend([0; 3].map(CellValue::I64));
        row
    }

    fn key(mut row: Vec<CellValue>) -> KeptColumn {
        row[7] = CellValue::I64(1);
        kept_column(&row).unwrap()
    }

    fn insert() -> InsertRowRequest {
        InsertRowRequest {
            target: TableTarget {
                schema: "dbo".into(),
                table: "T".into(),
            },
            values: vec![("Name".into(), text("Ada"))],
            expressions: Vec::new(),
        }
    }

    #[test]
    fn a_new_row_is_read_back_by_its_key() {
        let mut region = column("Region", "nvarchar", [20, 0, 0]);
        region[6] = text("Latin1_General_BIN2");
        let columns = [
            key(column("Id", "bigint", [8, 19, 0])),
            key(region),
            kept_column(&column("Name", "nvarchar", [100, 0, 0])).unwrap(),
        ];
        let (sql, params) = insert_with_triggers_sql(&insert(), &columns).unwrap();
        assert_eq!(
            sql,
            "SET NOCOUNT ON; DECLARE @sqlly_new TABLE \
             ([Id] bigint, [Region] nvarchar(10) COLLATE Latin1_General_BIN2); \
             DECLARE @sqlly_rows int; INSERT INTO [dbo].[T] ([Name]) \
             OUTPUT INSERTED.[Id], INSERTED.[Region] INTO @sqlly_new ([Id], [Region]) VALUES (@P1); \
             SET @sqlly_rows = @@ROWCOUNT; \
             SELECT t.* FROM [dbo].[T] AS t JOIN @sqlly_new AS n \
             ON t.[Id] = n.[Id] AND t.[Region] = n.[Region] WHERE @sqlly_rows = 1;"
        );
        assert_eq!(params, vec![SqlParam::String("Ada".into())]);
    }

    #[test]
    fn a_new_row_without_a_key_comes_from_the_insert() {
        let columns = [kept_column(&column("a]b", "int", [4, 10, 0])).unwrap()];
        let mut request = insert();
        request.values.clear();
        let (sql, _) = insert_with_triggers_sql(&request, &columns).unwrap();
        assert_eq!(
            sql,
            "SET NOCOUNT ON; DECLARE @sqlly_new TABLE ([a]]b] int); \
             DECLARE @sqlly_rows int; INSERT INTO [dbo].[T] OUTPUT INSERTED.[a]]b] INTO @sqlly_new ([a]]b]) DEFAULT VALUES; \
             SET @sqlly_rows = @@ROWCOUNT; SELECT [a]]b] FROM @sqlly_new WHERE @sqlly_rows = 1;"
        );
    }

    /// A row that was there before must not pass for the new one.
    #[test]
    fn a_given_key_is_looked_up_before_the_insert() {
        let columns = [
            key(column("Code", "nvarchar", [20, 0, 0])),
            key(column("Part", "uniqueidentifier", [16, 0, 0])),
        ];
        let mut request = insert();
        request.values.push(("code".into(), text("A1")));
        request.values.push(("Part".into(), text("0-0")));
        let (sql, params) = insert_with_triggers_sql(&request, &columns).unwrap();
        let before = "DECLARE @sqlly_before int = (SELECT COUNT(*) FROM [dbo].[T] \
             WITH (HOLDLOCK) WHERE [code] = @P4 AND [Part] = @P5); INSERT INTO";
        assert!(sql.contains(before), "{sql}");
        assert!(sql.contains("IF @sqlly_before > 0 SET @sqlly_rows = 0; SELECT t.*"));
        assert_eq!(params.len(), 5);
        assert_eq!(params[3..], params[1..3]);
    }

    /// A trigger may run in place of the INSERT and add nothing.
    #[test]
    fn a_replaced_insert_is_checked_or_refused() {
        let replaced = |kind: &str, in_key: i64, identity: i64| {
            let mut row = column("Id", kind, [4, 10, 0]);
            row[7..].clone_from_slice(&[in_key, identity, 1].map(CellValue::I64));
            insert_with_triggers_sql(&insert(), &[kept_column(&row).unwrap()])
        };
        for in_key in [0, 1] {
            let (sql, _) = replaced("int", in_key, 1).expect("told by its identity");
            assert!(sql.contains("IF SCOPE_IDENTITY() IS NULL SET @sqlly_rows = 0;"));
            assert!(replaced("int", in_key, 0).is_none());
        }
        assert!(replaced("uniqueidentifier", 1, 0).is_some());
        assert!(replaced("uniqueidentifier", 0, 0).is_none());
    }

    #[test]
    fn columns_are_declared_with_their_own_type() {
        for (kind, sizes, declared) in [
            ("int", [4, 10, 0], "int"),
            ("varchar", [40, 0, 0], "varchar(40)"),
            ("nchar", [40, 0, 0], "nchar(20)"),
            ("nvarchar", [-1, 0, 0], "nvarchar(max)"),
            ("varbinary", [-1, 0, 0], "varbinary(max)"),
            ("decimal", [9, 18, 4], "decimal(18, 4)"),
            ("float", [8, 53, 0], "float(53)"),
            ("datetime2", [7, 23, 3], "datetime2(3)"),
            ("timestamp", [8, 0, 0], "binary(8)"),
            ("ntext", [16, 0, 0], "nvarchar(max)"),
            ("vector", [20, 0, 0], "vector(3)"),
            ("uniqueidentifier", [16, 0, 0], "uniqueidentifier"),
        ] {
            let kept = kept_column(&column("c", kind, sizes)).unwrap();
            assert_eq!(kept.declared, declared);
        }
        let mut own = column("c", "Point", [-1, 0, 0]);
        own[2] = text("geo");
        assert_eq!(kept_column(&own).unwrap().declared, "[geo].[Point]");
    }

    #[tokio::test]
    async fn a_row_is_inserted_once() {
        let (mut client, seen) = connected().await;
        let columns = [key(column("Id", "int", [4, 10, 0]))];
        for columns in [&columns[..], &[]] {
            seen.lock().unwrap().texts.clear();
            let set = insert_on(&mut client, &insert(), columns).await.unwrap();
            assert_eq!(set.rows, vec![vec![CellValue::I64(1)]]);
            let sent = seen.lock().unwrap().texts.concat();
            assert_eq!(sent.matches("INSERT INTO").count(), 1, "{sent}");
            assert_eq!(sent.contains("INTO @sqlly_new"), !columns.is_empty());
        }
    }

    /// The test server answers a bare UPDATE with a row count only.
    #[tokio::test]
    async fn a_change_asks_for_its_own_row_count() {
        let (mut client, seen) = connected().await;
        let update = "UPDATE t SET n = 2 WHERE id = 1";
        let own = row_counts(&mut client).await.unwrap();
        assert_eq!(own, RowCounts::OfStatement);
        for counts in [own, RowCounts::OfAnswer] {
            seen.lock().unwrap().texts.clear();
            let changed = change_on(&mut client, counts, update, &[]).await;
            assert_eq!(changed.unwrap(), 1);
            let sent = seen.lock().unwrap().texts.concat();
            assert_eq!(sent.contains("@@ROWCOUNT"), counts == own, "{sent}");
        }
    }

    #[test]
    fn what_a_trigger_selects_is_not_the_row_count() {
        let set = |cell: CellValue| MaterializedResultSet {
            columns: Vec::new(),
            rows: vec![vec![cell]],
        };
        let sets = [set(CellValue::I64(7)), set(CellValue::I64(1))];
        assert_eq!(own_count(&sets), 1);
        // Two rows of a log, and the row itself was changed by someone else.
        let sets = [set(CellValue::I64(2)), set(CellValue::I64(0))];
        assert_eq!(own_count(&sets), 0);
        assert_eq!(own_count(&[]), 0);
    }
}
