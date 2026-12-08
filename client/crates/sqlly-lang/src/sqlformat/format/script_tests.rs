//! Scripts that carry more than SQL: sqlcmd and psql client commands, dbt /
//! Jinja templating, Snowflake stages, T-SQL money literals, odd control
//! characters, and the auto-detection that has to read all of them. Each
//! construct must come through byte for byte while the SQL around it is
//! formatted, and the formatter must never refuse the whole script for it.

use super::*;
use crate::sqlformat::minify;
use crate::sqlformat::prefs::*;
use crate::sqllex::NumberShape;

fn with(dialect: SqlDialect) -> SqlFormattingPreferences {
    SqlFormattingPreferences {
        dialect,
        ..Default::default()
    }
}

/// A spread of layouts, every one of which must format the script.
fn variants(dialect: SqlDialect) -> Vec<(&'static str, SqlFormattingPreferences)> {
    let base = with(dialect);
    let preset = |p| SqlFormattingPreferences {
        dialect,
        ..SqlFormattingPreferences::for_preset(p)
    };
    vec![
        ("default", base.clone()),
        (
            "multi-line",
            SqlFormattingPreferences {
                keep_short_queries_on_one_line: false,
                ..base.clone()
            },
        ),
        ("compact", preset(Preset::Compact)),
        ("expanded", preset(Preset::Expanded)),
        ("lowercase", preset(Preset::LowercaseKeywords)),
        ("preserve", preset(Preset::PreserveExisting)),
        (
            "tabs",
            SqlFormattingPreferences {
                use_editor_indentation: false,
                indent_style: IndentStyle::Tabs,
                ..base.clone()
            },
        ),
        (
            "narrow",
            SqlFormattingPreferences {
                max_line_length_raw: 30,
                ..base.clone()
            },
        ),
        (
            "leading commas",
            SqlFormattingPreferences {
                comma_style: CommaStyle::Leading,
                ..base.clone()
            },
        ),
        (
            "semicolon own line",
            SqlFormattingPreferences {
                semicolon_style: SemicolonStyle::OwnLine,
                ..base.clone()
            },
        ),
        (
            "always quote",
            SqlFormattingPreferences {
                identifier_quoting: IdentifierQuoting::AlwaysQuote,
                ..base.clone()
            },
        ),
        (
            "reflow block comments",
            SqlFormattingPreferences {
                format_inside_block_comments: true,
                ..base
            },
        ),
    ]
}

/// Formats `sql` under `dialect` in every layout of [`variants`]: never
/// refused, idempotent, and the same (with CRLF breaks) from CRLF input.
/// Returns the default
/// layout's output.
#[track_caller]
fn formats(dialect: SqlDialect, sql: &str) -> String {
    for (name, p) in variants(dialect) {
        let r = format_sql_report(sql, &p, None);
        assert_eq!(r.declined, None, "{name}: refused {sql:?}");
        let again = format_sql_report(&r.output, &p, None);
        assert_eq!(again.declined, None, "{name}: refused its own output");
        assert_eq!(again.output, r.output, "{name}: not idempotent");
        let crlf = format_sql_report(&sql.replace('\n', "\r\n"), &p, None);
        assert_eq!(crlf.declined, None, "{name}: refused the CRLF input");
        // CRLF in, CRLF out — every line break, kept text included. (A
        // one-line input has no break to follow.)
        let expected = if sql.contains('\n') {
            r.output.replace('\n', "\r\n")
        } else {
            r.output.clone()
        };
        assert_eq!(crlf.output, expected, "{name}: CRLF input differs");
        let again = format_sql_report(&crlf.output, &p, None);
        assert_eq!(again.output, crlf.output, "{name}: CRLF not idempotent");
    }
    format_sql(sql, &with(dialect), None)
}

#[track_caller]
fn assert_formats(dialect: SqlDialect, sql: &str, expected: &str) {
    assert_eq!(formats(dialect, sql), expected);
}

#[track_caller]
fn keeps(out: &str, pieces: &[&str]) {
    for piece in pieces {
        assert!(out.contains(piece), "{piece:?} not kept in:\n{out}");
    }
}

#[track_caller]
fn declines(dialect: SqlDialect, sql: &str) -> FormatDecline {
    let r = format_sql_report(sql, &with(dialect), None);
    assert_eq!(r.output, sql);
    r.declined.expect("expected the script to be refused")
}

/// The script reader's significant tokens: kind and text.
fn tokens(sql: &str, dialect: Dialect) -> Vec<(TokenKind, &str)> {
    script_tokens(sql, dialect)
        .into_iter()
        .filter(|t| t.kind != TokenKind::Whitespace)
        .map(|t| (t.kind, t.text))
        .collect()
}

const CLIENT_LINE: TokenKind = TokenKind::Comment(CommentShape::ClientLine);
const TEMPLATE: TokenKind = TokenKind::Comment(CommentShape::Template);
const VERBATIM: TokenKind = TokenKind::StringLit(StringShape::Verbatim);

// ---------------------------------------------------------------------------
// sqlcmd
// ---------------------------------------------------------------------------

const SQLCMD_SCRIPT: &str = ":setvar db \"Sales\"\n:on error exit\nuse [$(db)]\nGO\nselect * from $(schema).orders where region = '$(region)' and id = 1";

#[test]
fn sqlcmd_script_formats_around_its_commands_and_variables() {
    let expected = ":setvar db \"Sales\"\n:on error exit\nUSE [$(db)]\nGO\nSELECT\n    *\nFROM\n    $(schema).orders\nWHERE\n    region = '$(region)'\n    AND id = 1";
    assert_formats(SqlDialect::Tsql, SQLCMD_SCRIPT, expected);
    assert_formats(SqlDialect::AutoDetect, SQLCMD_SCRIPT, expected);
    let report = format_sql_report(SQLCMD_SCRIPT, &with(SqlDialect::AutoDetect), None);
    assert_eq!(report.dialect, Dialect::SqlServer);
}

#[test]
fn sqlcmd_command_lines_are_kept_whole_on_their_own_lines() {
    assert_formats(
        SqlDialect::Tsql,
        "select 1\n:r .\\other.sql\nselect 2",
        "SELECT 1\n:r .\\other.sql\nSELECT 2",
    );
    assert_formats(
        SqlDialect::Tsql,
        ":connect srv -U sa\n!!dir c:\\\n:out stdout\n:!! dir\n:XML ON\nselect a from t",
        ":connect srv -U sa\n!!dir c:\\\n:out stdout\n:!! dir\n:XML ON\nSELECT\n    a\nFROM\n    t",
    );
    // Indented, and inside a block: still a line of its own, at column 0.
    assert_formats(
        SqlDialect::Tsql,
        "begin\n   :r a.sql\nselect 1;\nend",
        "BEGIN\n:r a.sql\n    SELECT 1;\nEND",
    );
    // Inside parentheses the line is kept where it is.
    let out = formats(SqlDialect::Tsql, "insert into t values (1,\n:r rows.sql\n)");
    keeps(&out, &["\n:r rows.sql\n"]);
    assert_eq!(
        tokens(":setvar x 1\n:r f.sql", Dialect::SqlServer),
        [(CLIENT_LINE, ":setvar x 1"), (CLIENT_LINE, ":r f.sql")]
    );
}

#[test]
fn sqlcmd_lines_keep_trailing_blanks_and_the_line_ending() {
    assert_eq!(
        format_sql(
            ":setvar a 1   \r\nselect 1\r\n",
            &with(SqlDialect::Tsql),
            None
        ),
        ":setvar a 1   \r\nSELECT 1"
    );
    // The line token itself never holds the `\r`.
    let toks = script_tokens(":setvar a 1\r\nselect 1", Dialect::SqlServer);
    assert_eq!(toks[0].text, ":setvar a 1");
}

#[test]
fn sqlcmd_variables_are_kept_inside_names() {
    let out = formats(
        SqlDialect::Tsql,
        "select * from db_$(env).dbo.t where x = @p_$(n) and y in (select y from #t_$(n)) and z = $(a)$(b)",
    );
    keeps(&out, &["db_$(env).dbo.t", "@p_$(n)", "#t_$(n)", "$(a)$(b)"]);
    assert_eq!(
        tokens("db_$(env)x.t", Dialect::SqlServer),
        [
            (VERBATIM, "db_$(env)x"),
            (TokenKind::Dot, "."),
            (TokenKind::Ident(IdentQuote::None), "t")
        ]
    );
    // Without a `$(…)`, `$` stays a name character and `@p` a variable.
    assert_eq!(
        tokens("a$b @p $(x", Dialect::SqlServer)[..2],
        [
            (TokenKind::Ident(IdentQuote::None), "a$b"),
            (TokenKind::ParamMarker(ParamStyle::AtName), "@p")
        ]
    );
}

#[test]
fn sqlcmd_lines_are_only_recognised_at_line_start_with_a_known_command() {
    // Mid-line `:r` is a placeholder, not a command.
    assert_formats(SqlDialect::Tsql, "select 1 :r x", "SELECT 1 :r x");
    assert!(
        !tokens("select 1 :r x", Dialect::SqlServer)
            .iter()
            .any(|(k, _)| *k == CLIENT_LINE)
    );
    // A `:name` placeholder that starts a line stays in its statement.
    assert_formats(
        SqlDialect::Tsql,
        "select a from t where id =\n:id",
        "SELECT a FROM t WHERE id = :id",
    );
    assert_formats(
        SqlDialect::Tsql,
        "select a from t where id =\n:rows",
        "SELECT a FROM t WHERE id = :rows",
    );
    // `!=` starting a line is an operator.
    assert_formats(
        SqlDialect::Tsql,
        "select a from t where id\n!= 1",
        "SELECT a FROM t WHERE id != 1",
    );
}

#[test]
fn sqlcmd_syntax_outside_sql_server_is_still_refused() {
    for dialect in [
        SqlDialect::Postgresql,
        SqlDialect::Mysql,
        SqlDialect::Oracle,
    ] {
        assert_eq!(
            declines(dialect, "select * from $(db).t"),
            FormatDecline::LexError {
                kind: LexErrorKind::IllegalCharacter,
                offset: 14
            },
            "{dialect:?}"
        );
    }
    // An unclosed `$(` is no variable.
    assert!(matches!(
        declines(SqlDialect::Tsql, "select $(db from t"),
        FormatDecline::LexError {
            kind: LexErrorKind::IllegalCharacter,
            offset: 7
        }
    ));
    // `:r` under PostgreSQL is a psql variable, not a command line.
    assert_eq!(
        tokens(":r x", Dialect::Postgres)[0],
        (TokenKind::ParamMarker(ParamStyle::ColonName), ":r")
    );
}

// ---------------------------------------------------------------------------
// T-SQL money literals and `$` pseudo-columns
// ---------------------------------------------------------------------------

#[test]
fn tsql_money_literals_format() {
    let sql = "select $100.50 as a, -$5 as b, $.5 as c, +$423456.99 as d";
    let expected = "SELECT $100.50 AS a, -$5 AS b, $.5 AS c, +$423456.99 AS d";
    assert_formats(SqlDialect::Tsql, sql, expected);
    assert_formats(SqlDialect::AutoDetect, sql, expected);
    assert_eq!(
        tokens("$100.50 $.5 $7", Dialect::SqlServer),
        [
            (TokenKind::Number(NumberShape::Decimal), "$100.50"),
            (TokenKind::Number(NumberShape::Decimal), "$.5"),
            (TokenKind::Number(NumberShape::Integer), "$7"),
        ]
    );
}

#[test]
fn money_is_tsql_only() {
    assert_eq!(
        declines(SqlDialect::Mysql, "select $.5"),
        FormatDecline::LexError {
            kind: LexErrorKind::IllegalCharacter,
            offset: 7
        }
    );
    // `$1` is PostgreSQL's parameter, not money.
    assert_eq!(
        tokens("$1", Dialect::Postgres),
        [(TokenKind::ParamMarker(ParamStyle::DollarNum), "$1")]
    );
    // A bare `$5` does not make auto-detection pick T-SQL.
    assert_eq!(
        format_sql_report("select $5", &with(SqlDialect::AutoDetect), None).dialect,
        Dialect::Postgres
    );
}

#[test]
fn tsql_dollar_pseudo_columns_format() {
    let sql = "merge t using s on t.id = s.id when matched then update set a = s.a output $action, inserted.id;\nselect $identity, $rowguid, $node_id, $edge_id, $from_id, $to_id from g;\nselect $partition.pf(1)";
    let out = formats(SqlDialect::Tsql, sql);
    keeps(
        &out,
        &[
            "OUTPUT $action, inserted.id;",
            "$identity",
            "$rowguid",
            "$node_id",
            "$edge_id",
            "$from_id",
            "$to_id",
            "$partition.pf(1)",
        ],
    );
    // MERGE … OUTPUT $action with nothing else T-SQL about it.
    let auto = format_sql_report(sql, &with(SqlDialect::AutoDetect), None);
    assert_eq!(auto.declined, None);
    assert_eq!(auto.dialect, Dialect::SqlServer);
    assert_eq!(auto.output, out);
}

// ---------------------------------------------------------------------------
// dbt / Jinja
// ---------------------------------------------------------------------------

const DBT_MODEL: &str = "{{ config(materialized='table') }}\n\nselect id, {{ dbt_utils.star(from=ref('x')) }}\nfrom {{ ref('orders') }}\n{% if is_incremental() %}\nwhere updated_at > (select max(updated_at) from {{ this }})\n{% endif %}\n{# a comment with 'quote #}";

#[test]
fn dbt_model_formats_with_its_tags_kept() {
    let expected = "{{ config(materialized='table') }}\nSELECT\n    id,\n    {{ dbt_utils.star(from=ref('x')) }}\nFROM\n    {{ ref('orders') }}\n{% if is_incremental() %}\nWHERE\n    updated_at > (SELECT MAX(updated_at) FROM {{ this }})\n{% endif %}\n{# a comment with 'quote #}";
    for dialect in [
        SqlDialect::Postgresql,
        SqlDialect::Snowflake,
        SqlDialect::Bigquery,
        SqlDialect::Redshift,
        SqlDialect::AutoDetect,
    ] {
        assert_formats(dialect, DBT_MODEL, expected);
    }
    for dialect in [
        SqlDialect::Tsql,
        SqlDialect::Mysql,
        SqlDialect::Oracle,
        SqlDialect::Sqlite,
    ] {
        let out = formats(dialect, DBT_MODEL);
        keeps(
            &out,
            &[
                "{{ config(materialized='table') }}\n",
                "{{ dbt_utils.star(from=ref('x')) }}",
                "{{ ref('orders') }}",
                "{% if is_incremental() %}",
                "{{ this }}",
                "{% endif %}",
                "{# a comment with 'quote #}",
            ],
        );
    }
}

#[test]
fn jinja_tags_keep_their_text_byte_for_byte() {
    let sql = "{%- set cols = [\n    'a',\n      'b'   \n] -%}\nselect {% for c in cols %}{{ c }}{% if not loop.last %}, {% endif %}{% endfor %} from t";
    let out = formats(SqlDialect::Postgresql, sql);
    keeps(
        &out,
        &[
            "{%- set cols = [\n    'a',\n      'b'   \n] -%}",
            "{% for c in cols %}",
            "{{ c }}",
            "{% if not loop.last %}",
            "{% endif %}",
            "{% endfor %}",
        ],
    );
    assert_eq!(
        tokens("{{ a }}x{% b %}{# c #}", Dialect::Postgres),
        [
            // Not alone on its line: a value.
            (VERBATIM, "{{ a }}"),
            (TokenKind::Ident(IdentQuote::None), "x"),
            (TEMPLATE, "{% b %}"),
            (TEMPLATE, "{# c #}"),
        ]
    );
    assert_eq!(
        tokens("select {{ a }}", Dialect::Postgres)[1],
        (VERBATIM, "{{ a }}")
    );
    // Alone on its line between statements: a tag.
    assert_eq!(
        tokens("select 1;\n  {{ a }}  \nselect 2", Dialect::Postgres)[3],
        (TEMPLATE, "{{ a }}")
    );
    assert_eq!(
        tokens("{{ a }}\n{{ b }}\nselect 2", Dialect::Postgres)[..2],
        [(TEMPLATE, "{{ a }}"), (TEMPLATE, "{{ b }}")]
    );
}

#[test]
fn jinja_inside_strings_and_comments_is_left_alone() {
    let sql = "select '{{ not a tag' as x, {{ \"}}\" }} as y, '{% x' as z from t -- {{ nope";
    let out = formats(SqlDialect::Postgresql, sql);
    assert_eq!(
        out,
        "SELECT\n    '{{ not a tag' AS x,\n    {{ \"}}\" }} AS y,\n    '{% x' AS z\nFROM\n    t -- {{ nope"
    );
    // A quote inside a `{# … #}` comment ends nothing.
    assert_eq!(
        tokens("{# it's #} select 1", Dialect::Postgres)[0],
        (TEMPLATE, "{# it's #}")
    );
}

#[test]
fn unclosed_or_single_braces_are_still_refused() {
    assert_eq!(
        declines(SqlDialect::Postgresql, "select {{ ref('x') from t"),
        FormatDecline::LexError {
            kind: LexErrorKind::IllegalCharacter,
            offset: 7
        }
    );
    // An ODBC escape is not a template.
    assert_eq!(
        declines(SqlDialect::Tsql, "select {fn now()}"),
        FormatDecline::LexError {
            kind: LexErrorKind::IllegalCharacter,
            offset: 7
        }
    );
    assert!(matches!(
        declines(SqlDialect::Postgresql, "select 1 {% if x"),
        FormatDecline::LexError { offset: 9, .. }
    ));
}

// ---------------------------------------------------------------------------
// psql
// ---------------------------------------------------------------------------

#[test]
fn psql_meta_commands_are_kept_whole() {
    let sql = "\\set ON_ERROR_STOP on\n\\c mydb\nselect 1;\n\\d+ users\n\\i other.sql";
    let expected = "\\set ON_ERROR_STOP on\n\\c mydb\nSELECT 1;\n\\d+ users\n\\i other.sql";
    assert_formats(SqlDialect::Postgresql, sql, expected);
    assert_formats(SqlDialect::AutoDetect, sql, expected);
    assert_eq!(
        format_sql_report(sql, &with(SqlDialect::AutoDetect), None).dialect,
        Dialect::Postgres
    );
}

#[test]
fn psql_variables_stay_whole() {
    assert_formats(
        SqlDialect::Postgresql,
        "select :'name', :\"col\", :{?flag}, :plain from t",
        "SELECT :'name', :\"col\", :{?flag}, :plain FROM t",
    );
    // Written against a name, `:"Key"` is a Snowflake path step.
    assert!(
        !tokens("v:\"Key\"", Dialect::Postgres)
            .iter()
            .any(|(k, _)| *k == VERBATIM)
    );
}

#[test]
fn backslash_mid_line_is_still_refused() {
    assert_eq!(
        declines(SqlDialect::Postgresql, "select 1 \\g"),
        FormatDecline::LexError {
            kind: LexErrorKind::IllegalCharacter,
            offset: 9
        }
    );
    // psql meta-commands are PostgreSQL's alone.
    assert!(matches!(
        declines(SqlDialect::Tsql, "\\d users"),
        FormatDecline::LexError { offset: 0, .. }
    ));
}

#[test]
fn copy_from_stdin_rows_are_kept_byte_for_byte() {
    // A trailing tab (an empty last column), `\N`, and a blank row.
    let sql = "copy t (a, b) from stdin;\n1\tfoo\t\n\\N\tbar\n\n\\.\nselect 1;";
    let out = formats(SqlDialect::Postgresql, sql);
    keeps(&out, &["stdin;\n1\tfoo\t\n\\N\tbar\n\n\\.\nSELECT 1;"]);
    // CSV rows with quotes that do not balance as SQL.
    let csv = "copy t from stdin with (format csv);\n\"a, b\",'x\n\\.\nselect 1;";
    keeps(
        &formats(SqlDialect::Postgresql, csv),
        &["(format csv);\n\"a, b\",'x\n\\.\nSELECT 1;"],
    );
    // No `\.`: the rows run to the end.
    keeps(
        &formats(SqlDialect::Postgresql, "COPY t FROM STDIN;\n1\t'\n2\t--"),
        &["STDIN;\n1\t'\n2\t--"],
    );
}

#[test]
fn copy_rows_keep_a_note_on_the_statement_line() {
    let out = formats(
        SqlDialect::Postgresql,
        "copy t from stdin; -- rows\n1\tfoo\n\\.\nselect 1;",
    );
    keeps(&out, &["stdin; -- rows\n1\tfoo\n\\.\nSELECT 1;"]);
}

#[test]
fn psql_copy_meta_command_brings_its_rows() {
    let out = formats(
        SqlDialect::Postgresql,
        "\\copy t from stdin\n1\tx  \n\\.\nselect 2;",
    );
    assert_eq!(out, "\\copy t from stdin\n1\tx  \n\\.\nSELECT 2;");
}

#[test]
fn copy_to_stdout_has_no_rows() {
    assert_eq!(
        tokens("copy t to stdout;\nselect 1;", Dialect::Postgres)
            .iter()
            .filter(|(k, _)| *k == CLIENT_LINE)
            .count(),
        0
    );
    // `COPY … FROM 'file'` neither.
    assert_eq!(
        tokens("copy t from '/tmp/x';\nselect 1;", Dialect::Postgres)
            .iter()
            .filter(|(k, _)| *k == CLIENT_LINE)
            .count(),
        0
    );
}

// ---------------------------------------------------------------------------
// Snowflake stages
// ---------------------------------------------------------------------------

const SNOWFLAKE_STAGES: &str = "copy into t from @my_stage/path/file.csv file_format = (type = csv);\nlist @~/staged;\nput file:///tmp/x.csv @%orders;\nselect $1 from @db.sch.stage/dir/ (pattern => '.*');\nremove @\"My Stage\"/x;";

#[test]
fn snowflake_stage_references_are_kept() {
    for dialect in [SqlDialect::Snowflake, SqlDialect::AutoDetect] {
        let out = formats(dialect, SNOWFLAKE_STAGES);
        keeps(
            &out,
            &[
                "@my_stage/path/file.csv",
                "list @~/staged;",
                "put file:///tmp/x.csv @%orders;",
                "@db.sch.stage/dir/ (pattern",
                "remove @\"My Stage\"/x;",
            ],
        );
    }
    assert_eq!(
        format_sql_report(SNOWFLAKE_STAGES, &with(SqlDialect::AutoDetect), None).dialect,
        Dialect::Postgres
    );
    assert_eq!(tokens("list @~;", Dialect::Postgres)[1], (VERBATIM, "@~"));
}

#[test]
fn postgres_at_operators_are_not_stages() {
    assert_formats(
        SqlDialect::Postgresql,
        "select a @> b, a <@ b, x @@ q, @ -5, a@>b from t",
        "SELECT a @> b, a <@ b, x @@ q, @ -5, a @> b FROM t",
    );
    // In T-SQL `@name` is a variable.
    assert_eq!(
        tokens("@stage", Dialect::SqlServer),
        [(TokenKind::ParamMarker(ParamStyle::AtName), "@stage")]
    );
    // T-SQL arithmetic on a variable is not a stage path.
    assert_eq!(
        format_sql_report(
            "select @total/count(*) from t",
            &with(SqlDialect::AutoDetect),
            None
        )
        .dialect,
        Dialect::SqlServer
    );
}

// ---------------------------------------------------------------------------
// Control characters
// ---------------------------------------------------------------------------

#[test]
fn vertical_tab_and_form_feed_are_whitespace() {
    assert_formats(
        SqlDialect::Tsql,
        "select a\u{b}from t\u{c}where 1=1",
        "SELECT a FROM t WHERE 1 = 1",
    );
    assert_eq!(
        tokens("a\u{b}\u{c}b", Dialect::Postgres).len(),
        2,
        "VT and FF separate words"
    );
}

#[test]
fn nul_outside_strings_is_refused_with_its_offset() {
    for dialect in [
        SqlDialect::Tsql,
        SqlDialect::Postgresql,
        SqlDialect::AutoDetect,
    ] {
        assert_eq!(
            declines(dialect, "select 1\0"),
            FormatDecline::LexError {
                kind: LexErrorKind::IllegalCharacter,
                offset: 8
            }
        );
    }
    assert_eq!(
        declines(SqlDialect::Tsql, "select \u{1} from t"),
        FormatDecline::LexError {
            kind: LexErrorKind::IllegalCharacter,
            offset: 7
        }
    );
    // Inside a string or a comment it is just text.
    let out = formats(SqlDialect::Tsql, "select 'a\0b' /* \0 */ from t");
    keeps(&out, &["'a\0b'", "/* \0 */"]);
}

// ---------------------------------------------------------------------------
// Auto-detection
// ---------------------------------------------------------------------------

#[track_caller]
fn detects(sql: &str, dialect: Dialect) -> String {
    let p = with(SqlDialect::AutoDetect);
    let r = format_sql_report(sql, &p, None);
    assert_eq!(r.declined, None, "refused {sql:?}");
    assert_eq!(r.dialect, dialect, "{sql:?}");
    assert_eq!(lex_dialect_for(sql, SqlDialect::AutoDetect), dialect);
    assert_eq!(format_sql(&r.output, &p, None), r.output, "not idempotent");
    r.output
}

#[test]
fn auto_detect_reads_postgres_bodies_and_operators() {
    let out = detects(
        "create function f() returns int as $$ begin return arr[1]; end $$ language plpgsql;",
        Dialect::Postgres,
    );
    keeps(&out, &["$$ begin return arr[1]; end $$"]);
    let out = detects(
        "select a#>>'{c,d}', a#>'{c}', tags @> array['a'], b <@ c, a ?| array['x'] from t",
        Dialect::Postgres,
    );
    keeps(&out, &["#>>", "#>", "@>", "<@", "?|", "ARRAY['a']"]);
    let out = detects("select arr[1], b[1:2], c::int[] from t", Dialect::Postgres);
    keeps(&out, &["arr[1]", "b[1:2]", "INT[]"]);
}

#[test]
fn auto_detect_reads_mysql_variables_and_escapes() {
    let out = detects(
        "set @row := 0; select `id`, @row := @row + 1 from `t`",
        Dialect::MySql,
    );
    keeps(&out, &["@row := @row + 1", "`id`"]);
    let out = detects("select 'it\\'s', \"dq\" from t", Dialect::MySql);
    keeps(&out, &["'it\\'s'"]);
}

#[test]
fn auto_detect_reads_bigquery_arrays_with_backticks() {
    let out = detects("select [1, 2] as xs, x from `proj.ds.t`", Dialect::MySql);
    keeps(&out, &["[1, 2]", "`proj.ds.t`"]);
}

#[test]
fn auto_detect_reads_oracle_q_quotes() {
    let out = detects("select q'{a}', q'[it's]' from dual", Dialect::Oracle);
    keeps(&out, &["q'{a}'", "q'[it's]'"]);
}

#[test]
fn auto_detect_keeps_tsql_markers() {
    // PIVOT columns are T-SQL names, not subscripts.
    detects(
        "select * from t pivot (sum(v) for k in ([1], [2])) p",
        Dialect::SqlServer,
    );
    detects("select [a] from t", Dialect::SqlServer);
}

#[test]
fn broken_names_and_comments_are_not_retried_in_another_dialect() {
    // Read as PostgreSQL, `[a b` would be an operator and two names.
    let p = with(SqlDialect::AutoDetect);
    let r = format_sql_report("select [a  b from t", &p, None);
    assert_eq!(r.dialect, Dialect::SqlServer);
    assert!(matches!(
        r.declined,
        Some(FormatDecline::LexError {
            kind: LexErrorKind::UnterminatedQuotedIdent,
            ..
        })
    ));
    let r = format_sql_report("select [a] /* open", &p, None);
    assert!(matches!(
        r.declined,
        Some(FormatDecline::LexError {
            kind: LexErrorKind::UnterminatedBlockComment,
            ..
        })
    ));
    // Broken in every dialect: the sniffed dialect's error is reported.
    let r = format_sql_report("select 'open", &p, None);
    assert_eq!(
        r.declined,
        Some(FormatDecline::LexError {
            kind: LexErrorKind::UnterminatedString,
            offset: 7
        })
    );
    assert_eq!(r.dialect, Dialect::Postgres);
}

#[test]
fn a_fixed_dialect_is_never_swapped() {
    // MySQL's backslash escape under a pinned PostgreSQL setting.
    let p = with(SqlDialect::Postgresql);
    let r = format_sql_report("select 'it\\'s'", &p, None);
    assert!(r.declined.is_some());
    assert_eq!(r.dialect, Dialect::Postgres);
}

// ---------------------------------------------------------------------------
// Minify
// ---------------------------------------------------------------------------

#[test]
fn minify_keeps_client_lines_and_templates() {
    let out = minify(
        ":setvar db x\nselect *\n  from $(db).t\nGO",
        Dialect::SqlServer,
    );
    assert_eq!(out, ":setvar db x\nselect * from $(db).t\nGO");
    let out = minify(
        "copy t from stdin;\n1\tfoo\t\n\\.\nselect\n  1;",
        Dialect::Postgres,
    );
    assert_eq!(out, "copy t from stdin;\n1\tfoo\t\n\\.\nselect 1;");
    let out = minify(
        "select a\n{# note #}\nfrom {{ ref('t') }}\n{% if x %}\nwhere b = 1\n{% endif %}",
        Dialect::Postgres,
    );
    assert_eq!(
        out,
        "select a {# note #} from {{ ref('t') }} {% if x %} where b = 1 {% endif %}"
    );
}

// ---------------------------------------------------------------------------
// Layout and lexing bugs the scripts above showed up
// ---------------------------------------------------------------------------

#[test]
fn mysql_bit_literals_and_digit_names_stay_whole() {
    assert_formats(
        SqlDialect::Mysql,
        "select 0b01, 0b1x, 1st_place, b'01', 0x1F, 1e3, 1.5 from t",
        "SELECT 0b01, 0b1x, 1st_place, b'01', 0x1F, 1e3, 1.5 FROM t",
    );
    assert_eq!(
        tokens("0b01 0b1x 0b2", Dialect::MySql),
        [
            (TokenKind::Number(NumberShape::Hex), "0b01"),
            (TokenKind::Ident(IdentQuote::None), "0b1x"),
            (TokenKind::Ident(IdentQuote::None), "0b2"),
        ]
    );
    // Elsewhere `0b01` is not a literal of its own; nothing changes there.
    assert_eq!(
        tokens("0b01", Dialect::Postgres)[0],
        (TokenKind::Number(NumberShape::Integer), "0")
    );
}

#[test]
fn always_quote_leaves_copy_grammar_alone() {
    let p = SqlFormattingPreferences {
        identifier_quoting: IdentifierQuoting::AlwaysQuote,
        ..with(SqlDialect::Postgresql)
    };
    let sql = "copy t (a, b) from stdin;\n1\t2\n\\.\ncopy t to stdout with (format csv);";
    let r = format_sql_report(sql, &p, None);
    assert_eq!(r.declined, None);
    keeps(
        &r.output,
        &["(\"a\", \"b\")", "stdin;\n1\t2\n\\.\n", "stdout"],
    );
    for grammar in ["\"copy\"", "\"stdin\"", "\"stdout\""] {
        assert!(!r.output.contains(grammar), "{grammar} in {}", r.output);
    }
    assert_eq!(format_sql(&r.output, &p, None), r.output);
}

#[test]
fn snowflake_quoted_path_steps_stay_against_their_name() {
    assert_formats(
        SqlDialect::Snowflake,
        "select v:\"Key\"::string, v:\"a \"\" b\".c, src:items[0]:\"Name\", x::\"T\" from t",
        "SELECT v:\"Key\"::string, v:\"a \"\" b\".c, src:items[0]:\"Name\", x::\"T\" FROM t",
    );
    assert_eq!(
        tokens("v:\"Key\"", Dialect::Postgres)[1],
        (TokenKind::ParamMarker(ParamStyle::ColonName), ":\"Key\"")
    );
    // Standing apart, `:"col"` is a psql variable.
    assert_eq!(
        tokens("x = :\"col\"", Dialect::Postgres)[2],
        (VERBATIM, ":\"col\"")
    );
}

#[test]
fn a_comment_before_with_stays_at_the_statement_indent() {
    let multi_line = SqlFormattingPreferences {
        keep_short_queries_on_one_line: false,
        ..with(SqlDialect::Postgresql)
    };
    let sql = "with src as (select * from t)\nselect id from src";
    let bare = format_sql(sql, &multi_line, None);
    assert!(bare.starts_with("WITH\n    src AS ("), "{bare}");
    for comment in ["-- config", "/* config */"] {
        let commented = format!("{comment}\n\n{sql}");
        formats(SqlDialect::Postgresql, &commented);
        assert_eq!(
            format_sql(&commented, &multi_line, None),
            format!("{comment}\n{bare}")
        );
    }
    // After another statement too.
    let out = formats(
        SqlDialect::Postgresql,
        "select 1;\n-- c\nwith src as (select * from t) select id from src",
    );
    keeps(&out, &["SELECT 1;\n-- c\nWITH\n    src AS"]);
}
