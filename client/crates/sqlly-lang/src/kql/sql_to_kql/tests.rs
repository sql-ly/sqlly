use super::ast::MAX_DEPTH;
use super::*;

fn kql(sql: &str) -> String {
    let t = translate_tsql(sql);
    assert_ne!(t.verdict, Verdict::Unsupported, "{sql}: {:?}", t.caveats);
    t.kql.unwrap()
}

fn has(sql: &str, kind: CaveatKind) -> bool {
    translate_tsql(sql).caveats.iter().any(|c| c.kind == kind)
}

fn unsupported_kind(sql: &str) -> (UnsupportedKind, Span) {
    let t = translate_tsql(sql);
    assert_eq!(t.verdict, Verdict::Unsupported, "{sql}: {:?}", t.kql);
    assert!(t.kql.is_none());
    match t.caveats.first() {
        Some(Caveat {
            kind: CaveatKind::Unsupported(k),
            sql_range,
            ..
        }) => (*k, *sql_range),
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn corpus_supported() {
    let cases: &[(&str, &str)] = &[
        ("SELECT * FROM Events", "Events"),
        ("select a, b from T", "T\n| project a, b"),
        ("SELECT a AS x, b y FROM dbo.T", "T\n| project x = a, y = b"),
        (
            "SELECT TOP 10 * FROM T ORDER BY ts DESC",
            "T\n| top 10 by ts desc",
        ),
        (
            "SELECT * FROM T WHERE a = 1 AND (b > 2 OR c <> 3)",
            "T\n| where a == 1 and (b > 2 or c != 3)",
        ),
        (
            "SELECT * FROM T WHERE name = 'Bob'",
            "T\n| where name =~ 'Bob'",
        ),
        ("SELECT * FROM T WHERE NOT a = 1", "T\n| where not(a == 1)"),
        (
            "SELECT * FROM T WHERE a IN (1, 2, 3)",
            "T\n| where a in (1, 2, 3)",
        ),
        (
            "SELECT * FROM T WHERE s NOT IN ('a', 'b')",
            "T\n| where s !in~ ('a', 'b')",
        ),
        (
            "SELECT * FROM T WHERE a BETWEEN 1 AND 5",
            "T\n| where a between (1 .. 5)",
        ),
        (
            "SELECT * FROM T WHERE ts BETWEEN '2024-01-01' AND '2024-02-01'",
            "T\n| where ts between (datetime(2024-01-01) .. datetime(2024-02-01))",
        ),
        (
            "SELECT * FROM T WHERE ts >= '2024-01-01 10:00'",
            "T\n| where ts >= datetime(2024-01-01 10:00)",
        ),
        (
            "SELECT * FROM T WHERE s LIKE 'ab%'",
            "T\n| where s startswith 'ab'",
        ),
        (
            "SELECT * FROM T WHERE s LIKE '%ab'",
            "T\n| where s endswith 'ab'",
        ),
        (
            "SELECT * FROM T WHERE s LIKE '%a''b%'",
            "T\n| where s contains 'a\\'b'",
        ),
        (
            "SELECT * FROM T WHERE s NOT LIKE 'x'",
            "T\n| where s !~ 'x'",
        ),
        (
            "SELECT * FROM T WHERE s LIKE 'a_c%'",
            "T\n| where s matches regex '(?is)^a.c.*$'",
        ),
        (
            "SELECT * FROM T WHERE s LIKE '[a-c]x.%'",
            "T\n| where s matches regex '(?is)^[a-c]x\\\\..*$'",
        ),
        (
            "SELECT * FROM T WHERE s IS NULL OR t IS NOT NULL",
            "T\n| where isempty(s) or isnotempty(t)",
        ),
        ("SELECT COUNT(*) FROM T", "T\n| summarize count_ = count()"),
        (
            "SELECT city, COUNT(*) AS n FROM T GROUP BY city",
            "T\n| summarize n = count() by city",
        ),
        (
            "SELECT city, COUNT(DISTINCT user_id), SUM(x), AVG(y), MIN(z), MAX(z) FROM T GROUP BY city",
            "T\n| summarize count_distinct_user_id = count_distinct(user_id), sum_x = sum(x), avg_y = avg(y), min_z = min(z), max_z = max(z) by city",
        ),
        (
            "SELECT COUNT(email) AS c FROM T",
            "T\n| summarize c = countif(isnotempty(email))",
        ),
        (
            "SELECT city, COUNT(*) AS n FROM T GROUP BY city HAVING COUNT(*) > 5 ORDER BY n DESC",
            "T\n| summarize n = count() by city\n| where n > 5\n| sort by n desc",
        ),
        (
            "SELECT COUNT(*) AS n, city FROM T GROUP BY city ORDER BY 2",
            "T\n| summarize n = count() by city\n| sort by city asc\n| project n, city",
        ),
        (
            "SELECT YEAR(ts) AS y, SUM(amount) total FROM Sales GROUP BY YEAR(ts) ORDER BY y",
            "Sales\n| summarize total = sum(amount) by y = getyear(ts)\n| sort by y asc",
        ),
        (
            "SELECT o.id, c.name FROM Orders o INNER JOIN Customers c ON o.cust_id = c.id",
            "Orders\n| join kind=inner (Customers | project-rename c_name = name, c_id = id) on $left.cust_id == $right.c_id\n| project id, name = c_name",
        ),
        (
            "SELECT a.k, b.v FROM A a LEFT OUTER JOIN B b ON a.k = b.k AND a.x = b.x WHERE b.v > 1",
            "A\n| join kind=leftouter (B | project-rename b_v = v, b_k = k, b_x = x) on $left.k == $right.b_k, $left.x == $right.b_x\n| where b_v > 1\n| project k, v = b_v",
        ),
        (
            "SELECT * FROM A RIGHT JOIN B ON B.id = A.id FULL JOIN C ON C.id = B.id",
            "A\n| join kind=rightouter (B | project-rename B_id = id) on $left.id == $right.B_id\n| join kind=fullouter (C | project-rename C_id = id) on $left.B_id == $right.C_id",
        ),
        (
            "SELECT CASE WHEN a > 1 THEN 'big' WHEN a > 0 THEN 'small' END AS size FROM T",
            "T\n| project size = case(a > 1, 'big', a > 0, 'small', '')",
        ),
        (
            "SELECT CASE status WHEN 'A' THEN 1 ELSE 0 END FROM T",
            "T\n| project Column1 = case(status =~ 'A', 1, 0)",
        ),
        (
            "SELECT UPPER(a), LOWER(b), LEN(c), SUBSTRING(d, 2, 3), LEFT(e, 4) FROM T",
            "T\n| project Column1 = toupper(a), Column2 = tolower(b), Column3 = strlen(c), Column4 = substring(d, 1, 3), Column5 = substring(e, 0, 4)",
        ),
        (
            "SELECT DATEADD(day, -7, GETDATE()) AS d, DATEDIFF(hour, s, e) AS h FROM T",
            "T\n| project d = datetime_add('day', -7, now()), h = datetime_diff('hour', e, s)",
        ),
        (
            "SELECT ISNULL(a, 0) AS a, COALESCE(b, c, 'x') AS b, MONTH(ts) m, DAY(ts) d FROM T",
            "T\n| project a = coalesce(a, dynamic(0)), b = coalesce(b, c, 'x'), m = getmonth(ts), d = dayofmonth(ts)",
        ),
        (
            "SELECT CAST(a AS INT) i, CONVERT(varchar(20), b) s, CAST(ts AS date) d, TRY_CAST(x AS decimal(10, 2)) m FROM T",
            "T\n| project i = toint(a), s = substring(tostring(b), 0, 20), d = startofday(todatetime(ts)), m = round(todecimal(x), 2)",
        ),
        (
            "SELECT fname + ' ' + lname AS full_name, CONCAT(a, b) ab FROM People",
            "People\n| project full_name = strcat(fname, ' ', lname), ab = strcat(a, b)",
        ),
        (
            "SELECT DISTINCT city FROM T ORDER BY city",
            "T\n| project city\n| distinct city\n| sort by city asc",
        ),
        ("SELECT DISTINCT * FROM T", "T\n| distinct *"),
        (
            "SELECT *, a + 1 AS b FROM T LIMIT 5",
            "T\n| extend b = a + 1\n| take 5",
        ),
        (
            "SELECT [Odd Col], t.[where] FROM [My Table] t",
            "['My Table']\n| project ['Odd Col'], ['where']",
        ),
        (
            "SELECT a FROM T ORDER BY b ASC, c",
            "T\n| sort by b asc, c asc\n| project a",
        ),
        (
            "SELECT a * 2 AS d FROM T ORDER BY d DESC",
            "T\n| sort by a * 2 desc\n| project d = a * 2",
        ),
        (
            "SELECT -a % 3, (a + b) / 2 FROM T;",
            "T\n| project Column1 = -a % 3, Column2 = (a + b) / 2",
        ),
        (
            "SELECT a FROM T -- c\n /* x | y */ WHERE a > 1",
            "T\n| where a > 1\n| project a",
        ),
        ("SELECT a FROM T GROUP BY a", "T\n| summarize by a"),
        (
            "SELECT IIF(a > 1, 'y', 'n') AS f, ROUND(x, 2) r, ABS(y) z FROM T",
            "T\n| project f = iff(a > 1, 'y', 'n'), r = round(x, 2), z = abs(y)",
        ),
    ];
    assert!(cases.len() >= 30);
    for (sql, want) in cases {
        assert_eq!(kql(sql), *want, "{sql}");
    }
}

#[test]
fn corpus_unsupported() {
    use UnsupportedKind::*;
    let cases: &[(&str, UnsupportedKind, &str)] = &[
        (
            "SELECT * FROM T WHERE a IN (SELECT b FROM U)",
            Subquery,
            "(SELECT b FROM U)",
        ),
        (
            "SELECT * FROM (SELECT * FROM T) x",
            Subquery,
            "(SELECT * FROM T)",
        ),
        (
            "SELECT * FROM T WHERE EXISTS (SELECT 1 FROM U)",
            Subquery,
            "EXISTS",
        ),
        (
            "SELECT ROW_NUMBER() OVER (ORDER BY a) FROM T",
            WindowFunction,
            "OVER",
        ),
        (
            "WITH c AS (SELECT 1 AS x) SELECT * FROM c",
            CommonTableExpression,
            "WITH",
        ),
        (
            "SELECT a FROM T UNION SELECT a FROM U",
            SetOperation,
            "UNION",
        ),
        ("INSERT INTO T VALUES (1)", DataModification, "INSERT"),
        ("UPDATE T SET a = 1", DataModification, "UPDATE"),
        ("DELETE FROM T", DataModification, "DELETE"),
        ("DROP TABLE T", SchemaDefinition, "DROP"),
        ("EXEC sp_who", Procedure, "EXEC"),
        ("SELECT * FROM T WHERE a = @p", Variable, "@p"),
        ("SELECT 1; SELECT 2", MultipleStatements, "SELECT 2"),
        (
            "SELECT * FROM A CROSS JOIN B",
            CrossJoinOrApply,
            "CROSS JOIN",
        ),
        ("SELECT * FROM A, B", ImplicitJoin, ","),
        (
            "SELECT * FROM A JOIN B ON A.x > B.y",
            JoinCondition,
            "A.x > B.y",
        ),
        ("SELECT * FROM A JOIN B ON x = y", JoinCondition, "x = y"),
        ("SELECT SOUNDEX(a) FROM T", Function, "SOUNDEX(a)"),
        ("SELECT CAST(a AS xml) FROM T", DataType, "xml"),
        (
            "SELECT TOP 10 PERCENT * FROM T",
            TopPercentOrTies,
            "TOP 10 PERCENT",
        ),
        (
            "SELECT a FROM T ORDER BY a OFFSET 10 ROWS",
            Offset,
            "OFFSET 10 ROWS",
        ),
        ("SELECT * FROM T WITH (NOLOCK)", TableHint, "WITH"),
        ("SELECT 1", MissingFrom, "SELECT 1"),
        (
            "SELECT a, COUNT(*) FROM T GROUP BY b",
            NonGroupedColumn,
            "a",
        ),
        ("SELECT * FROM T WHERE a = NULL", NullComparison, "a = NULL"),
        ("SELECT * FROM T WHERE s LIKE t", LikePattern, "t"),
        ("SELECT x.a FROM T", UnknownTable, "x.a"),
        ("SELECT * FROM T WHERE COUNT(*) > 1", Syntax, "COUNT(*) > 1"),
        ("SELECT a FROM", Syntax, ""),
        ("", Syntax, ""),
        ("SELECT 'open FROM T", Syntax, "'open FROM T"),
        ("SELECT * FROM T FOR JSON AUTO", ForClause, "FOR"),
    ];
    for (sql, kind, frag) in cases {
        let (k, span) = unsupported_kind(sql);
        assert_eq!(k, *kind, "{sql}");
        assert_eq!(&sql[span.start..span.end], *frag, "{sql}");
    }
}

#[test]
fn caveats_and_verdicts() {
    assert_eq!(
        translate_tsql("SELECT a FROM T WHERE a > 1").verdict,
        Verdict::Verified
    );
    assert!(has(
        "SELECT * FROM T WHERE s = 'x'",
        CaveatKind::CaseInsensitiveComparison
    ));
    assert!(has(
        "SELECT * FROM T WHERE s > 'x'",
        CaveatKind::StringOrderingCaseSensitive
    ));
    assert!(!has(
        "SELECT * FROM T WHERE ts > '2024-01-01'",
        CaveatKind::StringOrderingCaseSensitive
    ));
    assert!(has(
        "SELECT * FROM T WHERE a <> 1",
        CaveatKind::ThreeValuedLogic
    ));
    assert!(has(
        "SELECT * FROM T WHERE s IS NULL",
        CaveatKind::NullVsEmptyString
    ));
    let t = translate_tsql("SELECT COUNT(DISTINCT u) FROM T");
    assert_eq!(
        t.kql.as_deref(),
        Some("T\n| summarize count_distinct_u = count_distinct(u)")
    );
    assert_eq!(t.verdict, Verdict::Verified);
    assert!(
        t.caveats
            .iter()
            .any(|c| c.kind == CaveatKind::CountDistinctExact && c.severity == Severity::Info)
    );
    assert!(has(
        "SELECT * FROM T ORDER BY a",
        CaveatKind::SortDirectionDefaulted
    ));
    assert!(has("SELECT TOP 5 * FROM T", CaveatKind::TopWithoutOrder));
    assert!(has(
        "SELECT GETDATE() AS n FROM T",
        CaveatKind::LocalTimeIsUtc
    ));
    assert!(!has(
        "SELECT GETUTCDATE() AS n FROM T",
        CaveatKind::LocalTimeIsUtc
    ));
    assert!(has(
        "SELECT * FROM A JOIN B ON A.k = B.k",
        CaveatKind::ExplicitJoinKind
    ));
    assert!(has(
        "SELECT * FROM A JOIN B ON A.k = B.k",
        CaveatKind::JoinSelectStar
    ));
    assert!(has(
        "SELECT a FROM sales.T",
        CaveatKind::SchemaQualifierDropped
    ));
    // A dropped database silently retargets the query: that is a warning.
    let t = translate_tsql("SELECT a FROM OtherDb.sales.T");
    assert_eq!(t.kql.as_deref(), Some("T\n| project a"));
    assert_eq!(t.verdict, Verdict::TranslatedWithCaveats);
    assert!(
        t.caveats
            .iter()
            .any(|c| c.kind == CaveatKind::DatabaseQualifierDropped
                && c.severity == Severity::Warning)
    );
    assert!(!has(
        "SELECT a FROM OtherDb.sales.T",
        CaveatKind::SchemaQualifierDropped
    ));
    assert!(!has(
        "SELECT a FROM dbo.T",
        CaveatKind::SchemaQualifierDropped
    ));
    assert!(has(
        "SELECT CONVERT(varchar, d, 120) AS s FROM T",
        CaveatKind::ConvertStyleIgnored
    ));
    assert!(has("SELECT NULL AS x FROM T", CaveatKind::TypedNull));
    assert!(has(
        "SELECT * FROM T WHERE s LIKE 'a_'",
        CaveatKind::LikeAsRegex
    ));
}

#[test]
fn mappings_point_at_both_sides() {
    let sql = "SELECT city, COUNT(*) AS n FROM T WHERE a > 1 GROUP BY city ORDER BY n DESC";
    let t = translate_tsql(sql);
    let k = t.kql.as_deref().unwrap();
    let find = |kind| t.mappings.iter().find(|m| m.kind == kind).copied().unwrap();
    let w = find(MappingKind::Filter);
    assert_eq!(&sql[w.sql_range.start..w.sql_range.end], "WHERE a > 1");
    assert_eq!(&k[w.kql_range.start..w.kql_range.end], "where a > 1");
    let s = find(MappingKind::Sort);
    assert_eq!(&sql[s.sql_range.start..s.sql_range.end], "ORDER BY n DESC");
    assert_eq!(&k[s.kql_range.start..s.kql_range.end], "sort by n desc");
    let g = find(MappingKind::Aggregate);
    assert_eq!(&sql[g.sql_range.start..g.sql_range.end], "GROUP BY city");
    assert_eq!(find(MappingKind::Source).kql_range, Span::new(0, 1));
}

#[test]
fn order_by_with_top_becomes_one_top_operator_mapped_from_both_clauses() {
    let sql = "SELECT TOP 5 city, COUNT(*) AS n FROM T GROUP BY city ORDER BY n DESC";
    let t = translate_tsql(sql);
    let k = t.kql.as_deref().unwrap();
    assert_eq!(k, "T\n| summarize n = count() by city\n| top 5 by n desc");
    let find = |kind| t.mappings.iter().find(|m| m.kind == kind).copied().unwrap();
    let (s, l) = (find(MappingKind::Sort), find(MappingKind::Limit));
    assert_eq!(s.kql_range, l.kql_range);
    assert_eq!(&k[l.kql_range.start..l.kql_range.end], "top 5 by n desc");
    assert_eq!(&sql[l.sql_range.start..l.sql_range.end], "TOP 5");
    // `top` takes one term only.
    let sql = "SELECT TOP (3) a FROM T ORDER BY a DESC, b";
    let t = translate_tsql(sql);
    let k = t.kql.as_deref().unwrap();
    assert_eq!(k, "T\n| sort by a desc, b asc\n| take 3\n| project a");
    let l = t.mappings.iter().find(|m| m.kind == MappingKind::Limit);
    let l = l.unwrap().kql_range;
    assert_eq!(&k[l.start..l.end], "take 3");
    // Without ORDER BY, TOP still takes.
    assert_eq!(kql("SELECT TOP 3 a FROM T"), "T\n| project a\n| take 3");
}

#[test]
fn crlf_and_deep_nesting_do_not_break() {
    let sql = "SELECT a\r\nFROM T\r\nWHERE a = 1";
    assert_eq!(kql(sql), "T\n| where a == 1\n| project a");
    let deep = format!("SELECT {}a{} FROM T", "(".repeat(500), ")".repeat(500));
    assert_eq!(unsupported_kind(&deep).0, UnsupportedKind::TooComplex);
    let neg = format!("SELECT {}a FROM T", "- ".repeat(500));
    assert_eq!(unsupported_kind(&neg).0, UnsupportedKind::TooComplex);
    let nots = format!("SELECT a FROM T WHERE {}a = 1", "NOT ".repeat(500));
    assert_eq!(unsupported_kind(&nots).0, UnsupportedKind::TooComplex);
    let long_and = format!("SELECT a FROM T WHERE {}a = 0", "a = 1 AND ".repeat(2000));
    assert!(kql(&long_and).contains("a == 1 and a == 1"));
}

#[test]
fn tsql_alias_equals_form_names_the_column() {
    assert_eq!(kql("SELECT n = name FROM T"), "T\n| project n = name");
    assert_eq!(
        kql("SELECT total = SUM(x), city FROM T GROUP BY city"),
        "T\n| summarize total = sum(x) by city\n| project total, city"
    );
    assert_eq!(
        kql("SELECT flag = a + 1, b FROM T"),
        "T\n| project flag = a + 1, b"
    );
    // A comparison that is not `name = …` at the top stays a comparison.
    assert_eq!(
        kql("SELECT CASE WHEN a = 1 THEN 'y' ELSE 'n' END AS f FROM T"),
        "T\n| project f = case(a == 1, 'y', 'n')"
    );
}

#[test]
fn null_checks_use_isempty_so_string_columns_work() {
    assert_eq!(
        kql("SELECT * FROM T WHERE email IS NULL"),
        "T\n| where isempty(email)"
    );
    assert_eq!(
        kql("SELECT * FROM T WHERE email IS NOT NULL"),
        "T\n| where isnotempty(email)"
    );
    assert_eq!(
        kql("SELECT * FROM T WHERE s LIKE '%'"),
        "T\n| where isnotempty(s)"
    );
    assert_eq!(
        kql("SELECT * FROM T WHERE s NOT LIKE '%%'"),
        "T\n| where isempty(s)"
    );
    // COUNT(col) on a string column must not quietly become COUNT(*).
    assert_eq!(
        kql("SELECT COUNT(email) FROM T"),
        "T\n| summarize count_email = countif(isnotempty(email))"
    );
    assert!(has(
        "SELECT COUNT(email) FROM T",
        CaveatKind::NullVsEmptyString
    ));
}

#[test]
fn untyped_column_matches_carry_a_case_caveat() {
    let k = CaveatKind::CaseSensitiveColumnMatch;
    assert!(has("SELECT * FROM T WHERE code = other_code", k));
    assert!(has("SELECT * FROM A a JOIN B b ON a.name = b.name", k));
    assert!(has("SELECT city, COUNT(*) FROM T GROUP BY city", k));
    assert!(has("SELECT DISTINCT city FROM T", k));
    assert!(has("SELECT * FROM T WHERE x IN (col1, col2)", k));
    assert!(has("SELECT a FROM T ORDER BY name", k));
    assert!(has("SELECT DISTINCT name FROM T ORDER BY name", k));
    // Literal comparisons are typed by the literal and need no such note.
    assert!(!has("SELECT a FROM T WHERE a = 1", k));
    assert!(!has("SELECT a FROM T WHERE s = 'x'", k));
    // The note is informational: it never downgrades the verdict.
    assert_eq!(
        translate_tsql("SELECT city FROM T GROUP BY city").verdict,
        Verdict::Verified
    );
}

#[test]
fn order_by_ordinal_beside_a_star_is_refused() {
    let sql = "SELECT *, a + 1 AS b FROM T ORDER BY 1";
    let (k, span) = unsupported_kind(sql);
    assert_eq!(k, UnsupportedKind::Syntax);
    assert_eq!(&sql[span.start..span.end], "1");
    assert_eq!(
        unsupported_kind("SELECT DISTINCT * FROM T ORDER BY 2").0,
        UnsupportedKind::Syntax
    );
    // Without a star the ordinal still resolves.
    assert_eq!(
        kql("SELECT a, b FROM T ORDER BY 2 DESC"),
        "T\n| sort by b desc\n| project a, b"
    );
}

/// Each of these came back as an error from a live cluster before.
#[test]
fn values_have_the_types_the_service_asks_for() {
    for (sql, want) in [
        // It compares no strings with `<` or `between`.
        ("name > 'M'", "strcmp(name, 'M') > 0"),
        (
            "name BETWEEN 'a' AND 'c'",
            "(strcmp(name, 'a') >= 0 and strcmp(name, 'c') <= 0)",
        ),
        (
            "name NOT BETWEEN 'a' AND 'c'",
            "not(strcmp(name, 'a') >= 0 and strcmp(name, 'c') <= 0)",
        ),
        ("ts > '20261225'", "ts > datetime(2026-12-25)"),
        (
            "ts BETWEEN '20261224' AND '20261225'",
            "ts between (datetime(2026-12-24) .. datetime(2026-12-25))",
        ),
        ("code = '20261225'", "code =~ '20261225'"),
        ("code > '20269999'", "strcmp(code, '20269999') > 0"),
        ("a = .5", "a == 0.5"),
        ("a = - -b", "a == -(-b)"),
        (
            "ts > DATEADD(day, -1, '2026-12-26')",
            "ts > datetime_add('day', -1, datetime(2026-12-26))",
        ),
        (
            "ts > DATEADD(day, 1, 'Dec 25 2026')",
            "ts > datetime_add('day', 1, todatetime('Dec 25 2026'))",
        ),
        (
            "DATEDIFF(hour, 0, ts) > DATEDIFF(hour, '20260101', 2)",
            "datetime_diff('hour', ts, datetime(1900-01-01)) > datetime_diff('hour', datetime_add('day', 2, datetime(1900-01-01)), datetime(2026-01-01))",
        ),
    ] {
        let sql = format!("SELECT * FROM T WHERE {sql}");
        assert_eq!(kql(&sql), format!("T\n| where {want}"), "{sql}");
    }
    for (sql, want) in [
        // Nor does it mix a long and a real; a dynamic number is either.
        ("IIF(a > 1, 1, 0.5)", "iff(a > 1, 1.0, 0.5)"),
        ("IIF(a > 1, b, -1)", "iff(a > 1, b, dynamic(-1))"),
        ("IIF(a > 1, NULL, 1)", "iff(a > 1, long(null), 1)"),
        ("ISNULL(a, .5)", "coalesce(a, dynamic(0.5))"),
        (
            "CASE WHEN a > 1 THEN 1 WHEN a > 0 THEN 0.5 END",
            "case(a > 1, 1.0, a > 0, 0.5, real(null))",
        ),
        (
            "CASE WHEN a > 1 THEN b ELSE 0 END",
            "case(a > 1, b, dynamic(0))",
        ),
    ] {
        let sql = format!("SELECT {sql} AS v FROM T");
        assert_eq!(kql(&sql), format!("T\n| project v = {want}"), "{sql}");
    }
}

#[test]
fn date_literals_convert_for_equality_and_in() {
    assert_eq!(
        kql("SELECT * FROM T WHERE ts = '2024-01-01'"),
        "T\n| where ts == datetime(2024-01-01)"
    );
    assert_eq!(
        kql("SELECT * FROM T WHERE ts <> '2024-01-01 10:00'"),
        "T\n| where ts != datetime(2024-01-01 10:00)"
    );
    assert_eq!(
        kql("SELECT * FROM T WHERE ts IN ('2024-01-01', '2024-02-01')"),
        "T\n| where ts in (datetime(2024-01-01), datetime(2024-02-01))"
    );
    assert_eq!(
        kql("SELECT * FROM T WHERE ts NOT IN ('2024-01-01')"),
        "T\n| where ts !in (datetime(2024-01-01))"
    );
    assert!(has(
        "SELECT * FROM T WHERE ts = '2024-01-01'",
        CaveatKind::DateLiteral
    ));
    assert!(!has(
        "SELECT * FROM T WHERE ts = '2024-01-01'",
        CaveatKind::CaseInsensitiveComparison
    ));
    // A mixed list, or a visibly string left side, stays a string match.
    assert_eq!(
        kql("SELECT * FROM T WHERE s IN ('2024-01-01', 'x')"),
        "T\n| where s in~ ('2024-01-01', 'x')"
    );
    assert_eq!(
        kql("SELECT * FROM T WHERE UPPER(s) = '2024-01-01'"),
        "T\n| where toupper(s) =~ '2024-01-01'"
    );
}

#[test]
fn duplicate_output_names_get_a_suffix_and_a_caveat() {
    let sql = "SELECT a.id, b.id FROM A a JOIN B b ON a.id = b.id";
    assert_eq!(
        kql(sql),
        "A\n| join kind=inner (B | project-rename b_id = id) on $left.id == $right.b_id\n| project id, id1 = b_id"
    );
    assert!(has(sql, CaveatKind::OutputColumnRenamed));
    assert_eq!(
        kql("SELECT COUNT(*) AS n, COUNT(*) FROM T"),
        "T\n| summarize n = count()\n| project n, n1 = n"
    );
    assert_eq!(kql("SELECT a, a FROM T"), "T\n| project a, a1 = a");
    // A generated name steps around a user alias instead of colliding.
    assert_eq!(
        kql("SELECT a + 1, b AS Column1 FROM T"),
        "T\n| project Column2 = a + 1, Column1 = b"
    );
    assert!(!has("SELECT a, b FROM T", CaveatKind::OutputColumnRenamed));
}

#[test]
fn cast_keeps_length_and_scale() {
    assert_eq!(
        kql("SELECT CAST(name AS varchar(3)) AS s FROM T"),
        "T\n| project s = substring(tostring(name), 0, 3)"
    );
    assert_eq!(
        kql("SELECT CAST(name AS nvarchar(MAX)) AS s FROM T"),
        "T\n| project s = tostring(name)"
    );
    assert_eq!(
        kql("SELECT CAST(x AS decimal(10, 2)) AS d FROM T"),
        "T\n| project d = round(todecimal(x), 2)"
    );
    assert_eq!(
        kql("SELECT CAST(x AS numeric(10)) AS d FROM T"),
        "T\n| project d = round(todecimal(x), 0)"
    );
    assert_eq!(
        kql("SELECT CAST(x AS decimal) AS d FROM T"),
        "T\n| project d = todecimal(x)"
    );
    let t = translate_tsql("SELECT CAST(ts AS datetimeoffset) AS d FROM T");
    assert_eq!(t.kql.as_deref(), Some("T\n| project d = todatetime(ts)"));
    assert!(t.caveats.iter().any(
        |c| c.kind == CaveatKind::TimeZoneOffsetDropped && c.severity == Severity::Warning
    ));
}

#[test]
fn substring_start_follows_tsql_at_the_edges() {
    assert_eq!(
        kql("SELECT SUBSTRING(s, 1, 3) AS x FROM T"),
        "T\n| project x = substring(s, 0, 3)"
    );
    // Start 0 eats one character of the length; start -1 eats two.
    assert_eq!(
        kql("SELECT SUBSTRING(s, 0, 3) AS x FROM T"),
        "T\n| project x = substring(s, 0, 2)"
    );
    assert_eq!(
        kql("SELECT SUBSTRING(s, -1, 3) AS x FROM T"),
        "T\n| project x = substring(s, 0, 1)"
    );
    assert_eq!(
        kql("SELECT SUBSTRING(s, 0, n) AS x FROM T"),
        "T\n| project x = substring(s, 0, max_of((n) - 1, 0))"
    );
    assert_eq!(
        kql("SELECT SUBSTRING(s, p, 3) AS x FROM T"),
        "T\n| project x = substring(s, max_of((p) - 1, 0), max_of((3) + min_of((p) - 1, 0), 0))"
    );
}

#[test]
fn like_edge_patterns() {
    assert_eq!(kql("SELECT * FROM T WHERE s LIKE ''"), "T\n| where s =~ ''");
    assert_eq!(
        kql("SELECT * FROM T WHERE s LIKE '[[]'"),
        "T\n| where s matches regex '(?is)^[\\\\[]$'"
    );
    // An unterminated `[` is a literal bracket, not a character class.
    assert_eq!(
        kql("SELECT * FROM T WHERE s LIKE 'a[b'"),
        "T\n| where s matches regex '(?is)^a\\\\[b$'"
    );
}

#[test]
fn multi_byte_identifiers_and_literals() {
    assert_eq!(
        kql("SELECT [Größe], naïve FROM [Tabelle Ä] WHERE stadt = N'München'"),
        "['Tabelle Ä']\n| where stadt =~ 'München'\n| project ['Größe'], ['naïve']"
    );
    let sql = "SELECT a FROM T WHERE s = '日本' AND x = @p";
    let (k, span) = unsupported_kind(sql);
    assert_eq!(k, UnsupportedKind::Variable);
    assert_eq!(&sql[span.start..span.end], "@p");
}

#[test]
fn three_table_join_uses_the_renamed_middle_key_downstream() {
    assert_eq!(
        kql(
            "SELECT b.grp, COUNT(*) AS n FROM A a JOIN B b ON a.id = b.id \
             JOIN C c ON c.id = b.id WHERE b.grp > 1 GROUP BY b.grp"
        ),
        "A\n| join kind=inner (B | project-rename b_grp = grp, b_id = id) on $left.id == $right.b_id\n\
         | join kind=inner (C | project-rename c_id = id) on $left.b_id == $right.c_id\n\
         | where b_grp > 1\n\
         | summarize n = count() by b_grp\n\
         | project grp = b_grp, n"
    );
}

#[test]
fn many_selects_and_oversized_input_stay_cheap() {
    // Thousands of top-level SELECTs used to rescan to the end for each.
    let many = "SELECT 1 ".repeat(20_000);
    let started = std::time::Instant::now();
    let t = translate_tsql(&many);
    assert_eq!(t.verdict, Verdict::Unsupported);
    // Reported, but not twenty thousand times over.
    assert!(
        !t.caveats.is_empty() && t.caveats.len() <= 64,
        "{}",
        t.caveats.len()
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let rows = format!("SELECT 1{}", " UNION ALL SELECT 1".repeat(10_000));
    assert_eq!(translate_tsql(&rows).verdict, Verdict::Unsupported);
    let huge = format!(
        "SELECT a FROM T WHERE a IN ({}0)",
        "1, ".repeat(MAX_SQL_BYTES / 3)
    );
    assert!(huge.len() > MAX_SQL_BYTES);
    let (k, span) = unsupported_kind(&huge);
    assert_eq!(k, UnsupportedKind::TooComplex);
    assert_eq!(span, Span::new(0, huge.len()));
}

/// No input may panic, and every reported range must be sliceable.
#[test]
fn arbitrary_input_never_panics_and_spans_stay_in_bounds() {
    const PIECES: &[&str] = &[
        "SELECT",
        "FROM",
        "WHERE",
        "GROUP BY",
        "ORDER BY",
        "HAVING",
        "JOIN",
        "ON",
        "AS",
        "TOP",
        "DISTINCT",
        "CASE",
        "WHEN",
        "THEN",
        "ELSE",
        "END",
        "LIKE",
        "IN",
        "IS",
        "NULL",
        "NOT",
        "AND",
        "OR",
        "BETWEEN",
        "CAST",
        "CONVERT",
        "COUNT",
        "SUM",
        "SUBSTRING",
        "T",
        "a",
        "b",
        "x.y",
        "[Größe]",
        "\"q\"",
        "'é%'",
        "N'日本'",
        "'2024-01-01'",
        "'open",
        "1",
        "0",
        "-1",
        "2.5",
        "(",
        ")",
        ",",
        ".",
        ";",
        "*",
        "=",
        "<>",
        "<",
        ">=",
        "+",
        "-",
        "/",
        "%",
        "@v",
        "#t",
        "--c\n",
        "/* c */",
        "/*",
        "\r\n",
        "\u{feff}",
        "ä",
        "🙂",
        "[",
        "]",
        "varchar(3)",
        "decimal(10,2)",
        "LIMIT",
        "OFFSET",
        "DESC",
        "ASC",
    ];
    // Small deterministic generator: no extra dependency, same cases every run.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..4000 {
        let len = 1 + (next() % 14) as usize;
        let mut sql = String::from(if next() % 4 == 0 { "" } else { "SELECT " });
        for _ in 0..len {
            sql.push_str(PIECES[(next() % PIECES.len() as u64) as usize]);
            if next() % 5 != 0 {
                sql.push(' ');
            }
        }
        let t = translate_tsql(&sql);
        assert_eq!(
            t.kql.is_none(),
            t.verdict == Verdict::Unsupported,
            "{sql:?}"
        );
        for c in &t.caveats {
            assert!(
                sql.get(c.sql_range.start..c.sql_range.end).is_some(),
                "caveat range {:?} in {sql:?}",
                c.sql_range
            );
        }
        let kql = t.kql.as_deref().unwrap_or_default();
        for m in &t.mappings {
            assert!(
                sql.get(m.sql_range.start..m.sql_range.end).is_some(),
                "sql mapping {:?} in {sql:?}",
                m.sql_range
            );
            assert!(
                kql.get(m.kql_range.start..m.kql_range.end).is_some(),
                "kql mapping {:?} in {kql:?}",
                m.kql_range
            );
        }
    }
}

/// The deepest accepted input must translate on a 1 MiB stack (the
/// Windows main-thread default) in a debug build.
#[test]
fn max_depth_fits_small_stack() {
    let n = MAX_DEPTH - 2;
    let inputs = vec![
        format!("SELECT {}a{} AS x FROM T", "(".repeat(n), ")".repeat(n)),
        format!(
            "SELECT {}a{} AS x FROM T",
            "UPPER(".repeat(n),
            ")".repeat(n)
        ),
        format!("SELECT a FROM T WHERE {}a = 1", "NOT ".repeat(n)),
        format!("SELECT {}1 AS x FROM T", "- ".repeat(n)),
        format!(
            "SELECT k, {}k{} AS x, SUM({}v{}) AS s FROM T GROUP BY k",
            "(".repeat(n),
            ")".repeat(n),
            "(".repeat(n),
            ")".repeat(n)
        ),
        format!(
            "SELECT {}1{} AS x FROM T",
            "CASE WHEN a = 1 THEN ".repeat(n / 2),
            " END".repeat(n / 2)
        ),
    ];
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            for sql in inputs {
                let t = translate_tsql(&sql);
                assert!(
                    t.kql.is_some()
                        || t.caveats
                            .iter()
                            .any(|c| c.kind
                                == CaveatKind::Unsupported(UnsupportedKind::TooComplex)),
                    "{sql}"
                );
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
