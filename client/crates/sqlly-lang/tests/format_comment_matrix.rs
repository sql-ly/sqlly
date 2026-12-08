//! Comment and trivia placement × option matrix for the SQL formatter.
//!
//! Drops awkward trivia (block comments with blank lines, tabs and trailing
//! spaces, nested comments, line comments, `formatter:off` regions,
//! multi-line strings, optimizer hints) into every interesting spot of a set
//! of host statements, formats under a spread of presets and options, with
//! LF and CRLF line endings, and checks that:
//!
//! - the formatter never declines for safety (the debug build's own
//!   assertion turns a safety decline into a panic, naming the input);
//! - a second pass changes nothing;
//! - line breaks all use the input's dominant ending;
//! - a `formatter:off` region comes out byte for byte;
//! - a comment written at the end of a code line stays on a code line.

use sqlly_lang::sqlformat::*;

/// Trivia and literals dropped into each `{}` of a host.
const BITS: &[(&str, &str)] = &[
    ("blk_blank", "/* a\n\n b */"),
    ("blk_2blank", "/* a\n\n\n b */"),
    ("blk_trail_sp", "/* a   \n b   \n*/"),
    ("blk_tabs", "/*\n\ta\n\t\tb\n*/"),
    ("blk_ws_only_line", "/* a\n   \n b */"),
    ("blk_nested", "/* a /* b\n\n c */ d */"),
    ("blk_one", "/* x */"),
    ("blk_empty", "/**/"),
    ("line", "-- c"),
    ("line_trail_sp", "-- c   "),
    ("line_empty", "--"),
    ("line2", "-- c\n-- d"),
    ("line_blank_line", "-- c\n\n-- d"),
    ("off_on", OFF_ON),
    ("off_only", "/* formatter:off */"),
    ("str_ml", "'a\n\n  b  \nc'"),
    ("str_trail", "'a   \nb'"),
    ("nstr_ml", "N'x\n\n-- not a comment\ny'"),
    ("hint", "/*+ INDEX(t i) */"),
];

const OFF_ON: &str = "-- formatter:off\nselect   1,2\n\n\nfrom   t ;\n-- formatter:on";

/// Host statements; `{}` is where a bit goes. `tsql` hosts only run under
/// dialects that lex T-SQL variables.
const HOSTS: &[(&str, &str, bool)] = &[
    ("lead1", "{}\nselect a, b from t where a = 1", false),
    ("lead_multi", "{}\nset nocount on;\nselect a from t;", false),
    ("between", "select a from t;\n{}\nselect b from u;", false),
    (
        "between_blank",
        "select a from t;\n\n{}\n\nselect b from u;",
        false,
    ),
    ("trail_stmt", "select a from t; {}\nselect b from u;", false),
    ("eof", "select a from t;\n{}", false),
    ("eof_nosemi", "select a from t {}", false),
    ("sel_list", "select a, {}\n b, c from t", false),
    ("sel_after_kw", "select {}\n a, b from t", false),
    ("before_from", "select a, b {}\nfrom t where a = 1", false),
    (
        "where",
        "select a from t where a = 1 {}\n and b = 2 or c = 3",
        false,
    ),
    ("paren", "select a from t where a in (1, {}\n 2, 3)", false),
    ("func", "select coalesce(a, {}\n b) from t", false),
    ("subq", "select a from (select b {}\n from u) x", false),
    (
        "case",
        "select case when a = 1 {}\n then 2 else 3 end from t",
        false,
    ),
    (
        "join",
        "select a from t {}\n join u on u.id = t.id {}\n left join v on v.id = u.id",
        false,
    ),
    (
        "cte",
        "with x as ({}\n select 1 as a), y as (select 2 as b) select * from x, y",
        false,
    ),
    (
        "insert",
        "insert into t (a, {}\n b) values (1, {}\n 2), (3, 4)",
        false,
    ),
    (
        "update",
        "update t set a = 1, {}\n b = 2 where c = 3",
        false,
    ),
    (
        "ddl",
        "create table t (a int not null, {}\n b varchar(10), {}\n constraint pk primary key (a))",
        false,
    ),
    ("block", "begin\n {}\n select 1;\n {}\nend", false),
    ("if", "if @x = 1 {}\n select 1 else {}\n select 2", true),
    (
        "proc",
        "create procedure p @a int as {}\nbegin\n set nocount on; {}\n select @a;\nend",
        true,
    ),
    ("go", "select 1\nGO\n{}\nselect 2\nGO", false),
    ("go_trail", "select 1\nGO {}\nselect 2", false),
    (
        "declare",
        "declare @a int = 1; {}\ndeclare @b int = 2;",
        true,
    ),
    (
        "try",
        "begin try {}\n select 1; end try begin catch {}\n throw; end catch",
        true,
    ),
    (
        "merge",
        "merge t using s on t.id = s.id {}\n when matched then update set a = s.a when not matched then insert (a) values (s.a);",
        false,
    ),
    ("union", "select 1 {}\n union all {}\n select 2", false),
    (
        "order",
        "select a from t group by a {}\n order by a desc",
        false,
    ),
];

fn variants() -> Vec<(&'static str, SqlFormattingPreferences)> {
    let d = SqlFormattingPreferences::default;
    vec![
        ("default", d()),
        (
            "compact",
            SqlFormattingPreferences::for_preset(Preset::Compact),
        ),
        (
            "expanded",
            SqlFormattingPreferences::for_preset(Preset::Expanded),
        ),
        (
            "preserve",
            SqlFormattingPreferences::for_preset(Preset::PreserveExisting),
        ),
        (
            "no_inline_comments",
            SqlFormattingPreferences {
                keep_inline_comments_inline: false,
                ..d()
            },
        ),
        (
            "always_quote",
            SqlFormattingPreferences {
                identifier_quoting: IdentifierQuoting::AlwaysQuote,
                ..d()
            },
        ),
        (
            "paren_bool",
            SqlFormattingPreferences {
                parenthesize_mixed_boolean_logic: true,
                ..d()
            },
        ),
        (
            "comma_lead",
            SqlFormattingPreferences {
                comma_style: CommaStyle::Leading,
                ..d()
            },
        ),
        (
            "align_comments",
            SqlFormattingPreferences {
                comment_style: CommentStyle::Align,
                ..d()
            },
        ),
        (
            "pg",
            SqlFormattingPreferences {
                dialect: SqlDialect::Postgresql,
                ..d()
            },
        ),
        (
            "tsql_narrow",
            SqlFormattingPreferences {
                dialect: SqlDialect::Tsql,
                max_line_length_raw: 40,
                ..d()
            },
        ),
    ]
}

/// Every `{}` of the host trails code on its line.
fn all_trailing(host: &str) -> bool {
    host.match_indices("{}")
        .all(|(i, _)| i > 0 && !host[..i].trim_end_matches(' ').ends_with('\n'))
}

/// The bit's text that must stay on a code line when it trailed code.
fn trailing_marker(bit: &str, p: &SqlFormattingPreferences) -> Option<&'static str> {
    match bit {
        "line" | "line_trail_sp" | "line2" if p.keep_inline_comments_inline => Some("-- c"),
        "blk_one" => Some("/* x */"),
        "hint" => Some("/*+"),
        _ => None,
    }
}

#[test]
fn comment_placement_matrix() {
    let mut problems: Vec<String> = Vec::new();
    let mut formatted = 0usize;
    for (vn, p) in variants() {
        let crlf_runs: &[bool] = if matches!(vn, "default" | "expanded" | "tsql_narrow") {
            &[false, true]
        } else {
            &[false]
        };
        for &(hn, host, tsql) in HOSTS {
            if tsql && p.dialect == SqlDialect::Postgresql {
                continue;
            }
            for &(bn, bit) in BITS {
                for &crlf in crlf_runs {
                    let mut input = host.replace("{}", bit);
                    if crlf {
                        input = input.replace('\n', "\r\n");
                    }
                    let case = format!("{hn}/{bn}/{vn}{}", if crlf { "/crlf" } else { "" });
                    let once = format_sql_report(&input, &p, None);
                    if once.declined.is_some() {
                        problems.push(format!("{case}: declined {:?}", once.declined));
                        continue;
                    }
                    formatted += 1;
                    let out = &once.output;
                    let twice = format_sql_report(out, &p, None);
                    if &twice.output != out {
                        problems.push(format!(
                            "{case}: not idempotent\n{out}\n-- second --\n{}",
                            twice.output
                        ));
                    }
                    let mixed = if crlf && input.contains('\n') {
                        out.replace("\r\n", "").contains(['\r', '\n'])
                    } else {
                        out.contains('\r')
                    };
                    if mixed {
                        problems.push(format!("{case}: mixed line endings {out:?}"));
                    }
                    if bn == "off_on" {
                        let region = if crlf {
                            OFF_ON.replace('\n', "\r\n")
                        } else {
                            OFF_ON.to_string()
                        };
                        if !out.contains(&region) {
                            problems.push(format!("{case}: region not verbatim\n{out}"));
                        }
                    }
                    if all_trailing(host)
                        && let Some(marker) = trailing_marker(bn, &p)
                        && out.lines().any(|l| l.trim_start().starts_with(marker))
                    {
                        problems.push(format!("{case}: trailing comment left its line\n{out}"));
                    }
                }
            }
        }
    }
    assert!(formatted > 6000, "only {formatted} cases formatted");
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n\n")
    );
}
