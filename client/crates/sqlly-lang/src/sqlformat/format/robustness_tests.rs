//! Regression tests for formatter correctness under awkward input and
//! non-default options: `formatter:off` regions in the middle of a
//! statement, `AlwaysQuote` never quoting grammar, idempotency, comment
//! placement, unbalanced input, and line endings.

use super::*;
use crate::sqlformat::prefs::*;

fn report(sql: &str, p: &SqlFormattingPreferences) -> FormatReport {
    format_sql_report(sql, p, None)
}

/// Format, insist the formatter did not decline, and insist a second pass
/// changes nothing. Returns the first pass.
fn fmt_ok(sql: &str, p: &SqlFormattingPreferences) -> String {
    let once = report(sql, p);
    assert_eq!(once.declined, None, "declined: {sql:?}\nprefs: {p:?}");
    let twice = report(&once.output, p);
    assert_eq!(
        twice.declined, None,
        "second pass declined: {:?}",
        once.output
    );
    assert_eq!(
        once.output, twice.output,
        "not idempotent for {sql:?}\nfirst:\n{}\nsecond:\n{}",
        once.output, twice.output
    );
    once.output
}

fn with_dialect(dialect: SqlDialect) -> SqlFormattingPreferences {
    SqlFormattingPreferences {
        dialect,
        ..Default::default()
    }
}

/// Every preset plus a few single-option variants that exercise the
/// comment and quoting paths.
fn option_matrix() -> Vec<SqlFormattingPreferences> {
    let d = SqlFormattingPreferences::default;
    let mut v: Vec<_> = Preset::all()
        .iter()
        .map(|p| SqlFormattingPreferences::for_preset(*p))
        .collect();
    v.push(SqlFormattingPreferences {
        identifier_quoting: IdentifierQuoting::AlwaysQuote,
        ..d()
    });
    v.push(SqlFormattingPreferences {
        parenthesize_mixed_boolean_logic: true,
        ..d()
    });
    v.push(SqlFormattingPreferences {
        keep_inline_comments_inline: false,
        ..d()
    });
    v.push(SqlFormattingPreferences {
        comma_style: CommaStyle::Leading,
        ..d()
    });
    v.push(SqlFormattingPreferences {
        comment_style: CommentStyle::Align,
        ..d()
    });
    v
}

const DIALECTS: [SqlDialect; 4] = [
    SqlDialect::Tsql,
    SqlDialect::Postgresql,
    SqlDialect::Mysql,
    SqlDialect::Sqlite,
];

// ---------------------------------------------------------------------------
// formatter:off / formatter:on in the middle of a statement
// ---------------------------------------------------------------------------

const REGION: &str = "-- formatter:off\nselect   1,2   \n\n\nfrom   t ;\n-- formatter:on";

/// `{}` marks where the protected region goes.
const MID_STATEMENT_HOSTS: &[&str] = &[
    "select a from t where a in (1, {}\n 2, 3)",
    "select coalesce(a, {}\n b) from t",
    "select a from (select b {}\n from u) x",
    "with x as ({}\n select 1 as a), y as (select 2 as b) select * from x, y",
    "insert into t (a, {}\n b) values (1, {}\n 2), (3, 4)",
    "create table t (a int not null, {}\n b varchar(10), {}\n constraint pk primary key (a))",
    "select a, {}\n b, c from t",
    "update t set a = 1, {}\n b = 2 where c = 3",
    "select case when a = 1 {}\n then 2 else 3 end from t",
    "select a from t {}\n join u on u.id = t.id",
];

#[test]
fn formatter_off_region_mid_statement_is_verbatim_under_every_option() {
    for host in MID_STATEMENT_HOSTS {
        let sql = host.replace("{}", REGION);
        for dialect in DIALECTS {
            for mut p in option_matrix() {
                p.dialect = dialect;
                let out = fmt_ok(&sql, &p);
                assert!(
                    out.contains(REGION),
                    "region not verbatim ({dialect:?}):\n{out}"
                );
            }
        }
    }
}

#[test]
fn formatter_off_region_formats_the_code_around_it() {
    let p = SqlFormattingPreferences::default();
    let out = fmt_ok(
        "select a from t where a in (1, -- formatter:off\n  2,    3\n-- formatter:on\n, 4)",
        &p,
    );
    assert_eq!(
        out,
        "SELECT\n    a\nFROM\n    t\nWHERE\n    a IN (1, -- formatter:off\n  2,    3\n-- formatter:on\n    , 4)"
    );
    // The code after the region is still formatted.
    let out = fmt_ok(
        "create table t (a int, -- formatter:off\n  b    int   ,\n-- formatter:on\n c varchar(10))",
        &p,
    );
    assert_eq!(
        out,
        "CREATE TABLE t (\n    a INT, -- formatter:off\n  b    int   ,\n-- formatter:on\n    c VARCHAR(10)\n)"
    );
}

#[test]
fn formatter_off_region_hides_its_semicolons_and_parens() {
    let p = SqlFormattingPreferences::default();
    // The `;` and the unbalanced `(` inside the region steer nothing.
    let sql = "select a, -- formatter:off\n f(  ;  ( \n-- formatter:on\n b from t;\nselect 2;";
    let out = fmt_ok(sql, &p);
    assert!(
        out.contains("-- formatter:off\n f(  ;  ( \n-- formatter:on"),
        "{out}"
    );
    assert!(out.ends_with("SELECT 2;"), "{out}");
}

#[test]
fn formatter_off_without_on_runs_to_the_end() {
    let p = SqlFormattingPreferences::default();
    let sql = "select a from t;\n-- formatter:off\nselect   b\nfrom   u;\nselect    c";
    let out = fmt_ok(sql, &p);
    assert_eq!(
        out,
        "SELECT\n    a\nFROM\n    t;\n-- formatter:off\nselect   b\nfrom   u;\nselect    c"
    );
}

#[test]
fn formatter_off_block_comment_spellings_on_one_line() {
    let p = SqlFormattingPreferences::default();
    let out = fmt_ok(
        "select a, /* formatter:off */ b  +  c /* formatter:on */ from t",
        &p,
    );
    assert_eq!(
        out,
        "SELECT a, /* formatter:off */ b  +  c /* formatter:on */ FROM t"
    );
    let out = fmt_ok(
        "select a, /* formatter: disable */ b  +  c /* formatter: enable */, d from t where x = 1 and y = 2",
        &p,
    );
    assert!(
        out.contains("/* formatter: disable */ b  +  c /* formatter: enable */"),
        "{out}"
    );
}

#[test]
fn formatter_off_hash_comment_in_mysql() {
    let p = with_dialect(SqlDialect::Mysql);
    let out = fmt_ok(
        "select a, # formatter:off\n  b  ,   c\n# formatter:on\n d from t",
        &p,
    );
    assert!(
        out.contains("# formatter:off\n  b  ,   c\n# formatter:on"),
        "{out}"
    );
}

#[test]
fn formatter_off_region_keeps_trailing_whitespace_and_blank_lines() {
    let p = SqlFormattingPreferences::default();
    let region = "-- formatter:off\nselect 'a   \nb'  ,  x   \n\n\n   from t\n-- formatter:on";
    let out = fmt_ok(&format!("select 1;\n{region}\nselect 2;"), &p);
    assert!(out.contains(region), "{out}");
}

#[test]
fn formatter_off_region_spans_go_batches() {
    let p = with_dialect(SqlDialect::Tsql);
    let region = "-- formatter:off\nselect   1\nGO\nselect   2\ngo\n-- formatter:on";
    let out = fmt_ok(&format!("{region}\nselect 3 from t\nGO"), &p);
    assert!(out.starts_with(region), "{out}");
    assert!(out.ends_with("SELECT\n    3\nFROM\n    t\nGO"), "{out}");
}

#[test]
fn formatter_off_with_custom_prefix_mid_statement() {
    let p = SqlFormattingPreferences {
        control_comment_prefix: "fmt".into(),
        ..Default::default()
    };
    let out = fmt_ok("select a, -- fmt: off\n  b  +  c\n-- fmt: on\n from t", &p);
    assert!(out.contains("-- fmt: off\n  b  +  c\n-- fmt: on"), "{out}");
    // The default prefix is just a comment now.
    let out = fmt_ok("select a, -- formatter:off\n  b  +  c from t", &p);
    assert!(out.contains("b + c"), "{out}");
}

#[test]
fn formatter_off_ignored_when_control_comments_are_off() {
    let p = SqlFormattingPreferences {
        respect_control_comments: false,
        ..Default::default()
    };
    let out = fmt_ok(
        "select a, -- formatter:off\n  b  +  c\n-- formatter:on\n from t",
        &p,
    );
    assert!(out.contains("b + c"), "{out}");
}

// ---------------------------------------------------------------------------
// AlwaysQuote quotes names, never grammar
// ---------------------------------------------------------------------------

fn always_quote(dialect: SqlDialect) -> SqlFormattingPreferences {
    SqlFormattingPreferences {
        dialect,
        identifier_quoting: IdentifierQuoting::AlwaysQuote,
        ..Default::default()
    }
}

/// Statements whose non-reserved grammar words the lexers read as names.
const GRAMMAR_STATEMENTS: &[&str] = &[
    "merge t using s on t.id = s.id when matched then update set a = s.a;",
    "call p(1)",
    "explain select a from t",
    "select a, row_number() over (partition by b order by c rows between unbounded preceding and current row) from t",
    "select extract(year from d) from t",
    "select * from t for update skip locked",
    "select interval '1' day, date '2020-01-01', timestamp '2020-01-01 00:00:00', a at time zone 'utc' from t",
    "select sysdate from dual",
    "select top 5 with ties a from t option (maxdop 1)",
    "waitfor delay '00:00:01'",
    "vacuum analyze t",
    "pragma foreign_keys = on",
    "show tables",
    "describe t",
    "replace into t values (1)",
    "rename table a to b",
    "lock table t in exclusive mode",
    "copy t from 'f'",
    "comment on table t is 'x'",
    "begin transaction",
    "declare c cursor for select 1; open c; close c; deallocate c",
    "select a from t where a ilike 'x' and b similar to 'y' and c between symmetric 1 and 2",
    "select a from t tablesample system (10)",
    "create index concurrently i on t using btree (a)",
    "alter table t add constraint c foreign key (a) references u (b) deferrable initially deferred",
    "select a from t1 cross apply f(a) x",
    "insert into t default values returning id",
    "select a from t where b is json and c like 'x' escape '!'",
    "fetch first 3 rows only",
    "refresh materialized view concurrently v",
];

/// Words from [`GRAMMAR_STATEMENTS`] that must never come out quoted.
const GRAMMAR_WORDS: &[&str] = &[
    "merge",
    "call",
    "explain",
    "rows",
    "unbounded",
    "preceding",
    "current",
    "row",
    "year",
    "skip",
    "locked",
    "day",
    "date",
    "timestamp",
    "at",
    "time",
    "zone",
    "sysdate",
    "ties",
    "maxdop",
    "delay",
    "waitfor",
    "vacuum",
    "analyze",
    "pragma",
    "show",
    "tables",
    "describe",
    "replace",
    "rename",
    "lock",
    "exclusive",
    "mode",
    "copy",
    "comment",
    "transaction",
    "cursor",
    "open",
    "close",
    "deallocate",
    "ilike",
    "similar",
    "symmetric",
    "tablesample",
    "system",
    "concurrently",
    "btree",
    "deferrable",
    "initially",
    "deferred",
    "apply",
    "returning",
    "json",
    "escape",
    "first",
    "only",
    "materialized",
    "top",
];

fn quoted_forms(word: &str) -> [String; 6] {
    let up = word.to_ascii_uppercase();
    [
        format!("[{word}]"),
        format!("\"{word}\""),
        format!("`{word}`"),
        format!("[{up}]"),
        format!("\"{up}\""),
        format!("`{up}`"),
    ]
}

#[test]
fn always_quote_never_quotes_grammar_words() {
    for dialect in [
        SqlDialect::Tsql,
        SqlDialect::Postgresql,
        SqlDialect::Mysql,
        SqlDialect::Sqlite,
        SqlDialect::Oracle,
    ] {
        let p = always_quote(dialect);
        for sql in GRAMMAR_STATEMENTS {
            let r = report(sql, &p);
            if matches!(r.declined, Some(FormatDecline::LexError { .. })) {
                continue;
            }
            assert_eq!(r.declined, None, "{dialect:?}: {sql}");
            for word in GRAMMAR_WORDS {
                for q in quoted_forms(word) {
                    assert!(
                        !r.output.contains(&q),
                        "{dialect:?} quoted grammar word {q}: {}",
                        r.output
                    );
                }
            }
            let again = report(&r.output, &p);
            assert_eq!(again.output, r.output, "{dialect:?} not idempotent: {sql}");
        }
    }
}

#[test]
fn always_quote_still_quotes_names() {
    let out = fmt_ok(
        "select o.id, qty as amount, [dbo].[t].x from dbo.orders o where o.type = 1 option (maxdop 1)",
        &always_quote(SqlDialect::Tsql),
    );
    assert!(out.contains("[o].[id]"), "{out}");
    assert!(out.contains("[qty] AS [amount]"), "{out}");
    assert!(out.contains("[dbo].[t].[x]"), "{out}");
    assert!(out.contains("[dbo].[orders] [o]"), "{out}");
    // The member of a qualified name is a name even when spelled like a
    // keyword; the hint name stays bare.
    assert!(out.contains("[o].[type]"), "{out}");
    assert!(
        out.contains("OPTION (MAXDOP 1)") || out.contains("OPTION(maxdop 1)"),
        "{out}"
    );

    let out = fmt_ok(
        "select a, b from orders where c = 1",
        &always_quote(SqlDialect::Postgresql),
    );
    assert!(out.contains("\"a\""), "{out}");
    assert!(out.contains("\"orders\""), "{out}");
    // A qualifier spelled like a grammar word is still a name.
    let out = fmt_ok(
        "select merge.a from merge",
        &always_quote(SqlDialect::Postgresql),
    );
    assert!(out.contains("\"merge\".\"a\""), "{out}");
}

#[test]
fn always_quote_merge_is_idempotent() {
    for dialect in DIALECTS {
        fmt_ok(
            "merge t using s on t.id = s.id -- c\n when matched then update set a = s.a when not matched then insert (a) values (s.a);",
            &always_quote(dialect),
        );
    }
}

// The safety check sees a keyword turned into a quoted name.

fn equivalent(input: &str, output: &str, dialect: Dialect, quoting: IdentifierQuoting) -> bool {
    let p = SqlFormattingPreferences {
        identifier_quoting: quoting,
        ..Default::default()
    };
    tokens_equivalent(
        &script_tokens(input, dialect),
        &script_tokens(output, dialect),
        &p,
    )
}

#[test]
fn safety_check_rejects_quoted_grammar() {
    use IdentifierQuoting::*;
    let pg = Dialect::Postgres;
    let ss = Dialect::SqlServer;
    // A keyword-spelled word gaining quotes outside a dotted name.
    assert!(!equivalent(
        "merge t using s",
        "\"merge\" t using s",
        pg,
        AlwaysQuote
    ));
    assert!(!equivalent("call p(1)", "[call] p(1)", ss, AlwaysQuote));
    assert!(!equivalent(
        "rows between unbounded preceding",
        "rows between \"unbounded\" preceding",
        pg,
        AlwaysQuote
    ));
    assert!(!equivalent(
        "select 1 from t",
        "select 1 [from] t",
        ss,
        AlwaysQuote
    ));
    // A quoted name turning into a bare keyword.
    assert!(!equivalent(
        "select [from] x",
        "select from x",
        ss,
        RemoveUnnecessaryQuotes
    ));
    // What quoting may legitimately do.
    assert!(equivalent(
        "select a from t",
        "select [a] from [t]",
        ss,
        AlwaysQuote
    ));
    assert!(equivalent(
        "select o.type from o",
        "select [o].[type] from [o]",
        ss,
        AlwaysQuote
    ));
    assert!(equivalent(
        "select merge.a",
        "select \"merge\".\"a\"",
        pg,
        AlwaysQuote
    ));
    assert!(equivalent(
        "select [a] from t",
        "select a from t",
        ss,
        RemoveUnnecessaryQuotes
    ));
    // Without a quoting option nothing may change quotes at all.
    assert!(!equivalent("select a", "select [a]", ss, PreserveExisting));
}

// ---------------------------------------------------------------------------
// Idempotency under non-default options
// ---------------------------------------------------------------------------

#[test]
fn mixed_boolean_parens_are_idempotent_with_comments() {
    let p = SqlFormattingPreferences {
        parenthesize_mixed_boolean_logic: true,
        keep_short_queries_on_one_line: false,
        ..Default::default()
    };
    for comment in ["-- c", "/* x */", "/* a\n\n b */", "-- c\n-- d"] {
        let sql = format!(
            "select aaaaaaaaaaaa, bbbbbbbbbbbb from t where a = 1 {comment}\n and b = 2 or c = 3"
        );
        let out = fmt_ok(&sql, &p);
        assert!(out.contains("(a = 1"), "{out}");
    }
    let out = fmt_ok(
        "select aaaaaaaaaaaa, bbbbbbbbbbbb from tttttttt where a = 1 and b = 2 or c = 3",
        &p,
    );
    assert!(
        out.contains("WHERE\n    (a = 1 AND b = 2)\n    OR c = 3"),
        "{out}"
    );
    for preset in Preset::all() {
        let mut p = SqlFormattingPreferences::for_preset(*preset);
        p.parenthesize_mixed_boolean_logic = true;
        fmt_ok(
            "select a from t where a = 1 /* x */\n and b = 2 or c = 3 and d = 4 -- e\n or f = 5",
            &p,
        );
    }
}

#[test]
fn if_with_line_comments_is_idempotent_when_comments_leave_the_line() {
    let p = SqlFormattingPreferences {
        dialect: SqlDialect::Tsql,
        keep_inline_comments_inline: false,
        ..Default::default()
    };
    let out = fmt_ok("if @x = 1 -- c\n select 1 else -- d\n select 2", &p);
    assert_eq!(
        out,
        "IF @x = 1\n    -- c\n    SELECT\n        1\nELSE\n    -- d\n    SELECT\n        2"
    );
    fmt_ok(
        "select a, -- c\n b from t; -- d\nselect 2\nGO -- e\nselect 3",
        &p,
    );
}

#[test]
fn update_with_formatter_off_is_idempotent_under_preserve() {
    let p = SqlFormattingPreferences::for_preset(Preset::PreserveExisting);
    fmt_ok(
        &format!("update t set a = 1, {REGION}\n b = 2 where c = 3"),
        &p,
    );
}

// ---------------------------------------------------------------------------
// Comment placement
// ---------------------------------------------------------------------------

#[test]
fn own_line_block_comment_stays_above_a_one_line_statement() {
    let p = SqlFormattingPreferences::default();
    assert_eq!(fmt_ok("/* x */\nselect 1", &p), "/* x */\nSELECT 1");
    assert_eq!(
        fmt_ok("/* x */\nselect 1;\n/* y */\nselect 2;", &p),
        "/* x */\nSELECT 1;\n/* y */\nSELECT 2;"
    );
    // Written on the statement's line, it stays there.
    assert_eq!(fmt_ok("/* x */ select 1;", &p), "/* x */ SELECT 1;");
    let p = SqlFormattingPreferences::for_preset(Preset::Compact);
    assert_eq!(
        fmt_ok("select 1;\n  /* x */\nselect 2 from t;", &p),
        "SELECT 1;\n/* x */\nSELECT 2 FROM t;"
    );
}

#[test]
fn trailing_line_comments_stay_on_their_code_line() {
    let p = SqlFormattingPreferences::default();
    let cases: &[(&str, &str)] = &[
        ("select a, b -- c\nfrom t where a = 1", "    b -- c\nFROM"),
        ("select a, -- c\n b, c from t", "    a, -- c\n    b,"),
        (
            "select a from t; -- c\nselect b from u;",
            "    t; -- c\nSELECT",
        ),
        (
            "select 1 -- c\n union all -- d\n select 2",
            "    1 -- c\nUNION ALL -- d\n",
        ),
        (
            "select a from t group by a -- c\n order by a desc",
            "    a -- c\nORDER BY",
        ),
        (
            "insert into t (a, -- c\n b) values (1, 2)",
            "INSERT INTO t (a, -- c\n    b)",
        ),
        (
            "select a from t where a in (1, -- c\n 2, 3)",
            "IN (1, -- c\n",
        ),
        (
            "create table t (a int not null, -- c\n b varchar(10))",
            "    a INT NOT NULL, -- c\n    b VARCHAR(10)",
        ),
        (
            "merge t using s on t.id = s.id -- c\n when matched then delete;",
            "ON t.id = s.id -- c\nWHEN",
        ),
    ];
    for (sql, want) in cases {
        let out = fmt_ok(sql, &p);
        assert!(out.contains(want), "{sql:?}\nwant {want:?} in:\n{out}");
    }
    let p = with_dialect(SqlDialect::Tsql);
    let out = fmt_ok(
        "create procedure p @a int as -- c\nbegin\n set nocount on; -- d\n select @a;\nend",
        &p,
    );
    assert!(out.contains("AS -- c\nBEGIN"), "{out}");
    assert!(out.contains("SET NOCOUNT ON; -- d\n"), "{out}");
    let out = fmt_ok("declare @a int = 1; -- c\ndeclare @b int = 2;", &p);
    assert_eq!(out, "DECLARE @a INT = 1; -- c\nDECLARE @b INT = 2;");
}

#[test]
fn trailing_block_comments_stay_on_their_code_line() {
    let p = SqlFormattingPreferences::default();
    let long = SqlFormattingPreferences {
        keep_short_queries_on_one_line: false,
        ..Default::default()
    };
    assert!(fmt_ok("select a from t; /* x */\nselect b from u;", &p).contains("t; /* x */\n"));
    assert!(
        fmt_ok(
            "create table t (a int not null, /* x */\n b varchar(10), c int, d int)",
            &long
        )
        .contains("    a INT NOT NULL, /* x */\n")
    );
    // A block comment between code on one line stays between that code.
    assert!(fmt_ok("select a /* x */ from t", &p).contains("a /* x */ FROM"));
}

#[test]
fn trailing_comments_under_every_option() {
    let sql = "select a, -- one\n b /* two */\nfrom t; -- three\nselect c from u where d = 1 -- four\n and e = 2";
    for p in option_matrix() {
        let out = fmt_ok(sql, &p);
        if p.keep_inline_comments_inline {
            for c in ["-- one", "/* two */", "-- three", "-- four"] {
                assert!(
                    !out.lines().any(|l| l.trim_start().starts_with(c)),
                    "{c} left its code line:\n{out}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Unbalanced input
// ---------------------------------------------------------------------------

const UNBALANCED: &[&str] = &[
    "end end ) ) begin",
    ")",
    "end",
    "select a from t)",
    "select a from t)\nend\nselect 1",
    "select (1, (2",
    "select 1)) from t where (a = 1 or b = 2))) and c = 3",
    "case when end end",
    "( ( (",
    ") ) )",
    "begin end end",
    "insert into t (a values (1",
    "with x as (select 1 select 2",
    "create table t (a int, b",
    "select a from t; ) ; end;",
    "if ) else ( begin",
    "select f(a)) , b) from t",
];

#[test]
fn unbalanced_input_keeps_every_token() {
    for sql in UNBALANCED {
        for dialect in [
            SqlDialect::AutoDetect,
            SqlDialect::Tsql,
            SqlDialect::Postgresql,
            SqlDialect::Mysql,
            SqlDialect::Oracle,
        ] {
            for mut p in option_matrix() {
                p.dialect = dialect;
                // Not declined means the re-lexed output holds every token.
                fmt_ok(sql, &p);
            }
        }
    }
}

#[test]
fn stray_close_paren_is_kept_in_place() {
    let p = with_dialect(SqlDialect::Tsql);
    assert_eq!(fmt_ok("end end ) ) begin", &p), "END\nEND\n) )\nBEGIN");
    assert_eq!(fmt_ok("select a from t)", &p), "SELECT a FROM t )");
}

// ---------------------------------------------------------------------------
// Line endings
// ---------------------------------------------------------------------------

#[test]
fn crlf_input_gives_crlf_output() {
    let p = SqlFormattingPreferences {
        keep_short_queries_on_one_line: false,
        ..Default::default()
    };
    let out = fmt_ok("select a,\r\n b\r\nfrom t\r\nwhere a = 1 and b = 2\r\n", &p);
    assert!(out.contains("\r\n"), "{out:?}");
    assert!(!out.replace("\r\n", "").contains(['\r', '\n']), "{out:?}");
}

#[test]
fn crlf_string_literal_contents_are_kept() {
    let p = SqlFormattingPreferences::default();
    // CRLF script: the CRLF inside the string is data, and every other
    // break is CRLF too.
    let out = fmt_ok("select 'a\r\nb' as s, c\r\nfrom t\r\n", &p);
    assert!(out.contains("'a\r\nb'"), "{out:?}");
    assert!(!out.replace("\r\n", "").contains(['\r', '\n']), "{out:?}");
    // LF script with a CRLF inside a string: the string keeps its CRLF, the
    // layout uses LF.
    let out = fmt_ok("select 'a\r\nb' as s, c\nfrom t\nwhere x = 1\n", &p);
    assert!(out.contains("'a\r\nb'"), "{out:?}");
    assert_eq!(out.matches('\r').count(), 1, "{out:?}");
    // A bare LF inside a string of a CRLF script stays a bare LF.
    let out = fmt_ok("select 'a\nb' as s, c\r\nfrom t\r\nwhere x = 1\r\n", &p);
    assert!(out.contains("'a\nb'"), "{out:?}");
}

#[test]
fn crlf_formatter_off_region_is_byte_for_byte() {
    for dialect in DIALECTS {
        let p = with_dialect(dialect);
        let region = REGION.replace('\n', "\r\n");
        let sql = format!("select a, {region}\r\n b from t\r\n");
        let out = fmt_ok(&sql, &p);
        assert!(out.contains(&region), "{dialect:?}: {out:?}");
        assert!(
            !out.replace("\r\n", "").contains(['\r', '\n']),
            "{dialect:?}: {out:?}"
        );
    }
}

#[test]
fn crlf_comments_take_the_dominant_ending() {
    let p = SqlFormattingPreferences::default();
    let out = fmt_ok("/* one\r\n   two */\r\nselect a, -- c\r\n b from t\r\n", &p);
    assert!(!out.replace("\r\n", "").contains(['\r', '\n']), "{out:?}");
    assert!(out.starts_with("/* one\r\n   two */\r\n"), "{out:?}");
}

#[test]
fn dominant_line_ending_detection() {
    assert!(crlf_dominant("a\r\nb\r\nc\n"));
    assert!(!crlf_dominant("a\r\nb\nc\n"));
    assert!(!crlf_dominant("a\nb"));
    assert!(!crlf_dominant("select 1"));
}
