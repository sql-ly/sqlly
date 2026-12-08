//! The formatter's input limits (nesting depth, input and output size), its
//! panic guard, and the plain-English decline descriptions.

use super::limits::measure_nesting;
use super::*;
use crate::sqlformat::prefs::*;

const L: usize = MAX_NESTING_DEPTH;

fn prefs(dialect: SqlDialect) -> SqlFormattingPreferences {
    SqlFormattingPreferences {
        dialect,
        ..SqlFormattingPreferences::default()
    }
}

/// A nesting shape: its dialect and the SQL nested `n` levels deep (every
/// shape here counts exactly one level per repetition).
struct Shape {
    name: &'static str,
    dialect: SqlDialect,
    build: fn(usize) -> String,
}

fn shapes() -> Vec<Shape> {
    fn s(name: &'static str, dialect: SqlDialect, build: fn(usize) -> String) -> Shape {
        Shape {
            name,
            dialect,
            build,
        }
    }
    use SqlDialect::*;
    vec![
        s("parentheses", Postgresql, |n| {
            format!("select {}1{}", "(".repeat(n), ")".repeat(n))
        }),
        s("derived tables", Postgresql, |n| {
            format!(
                "select * from {}t{}",
                "(select * from ".repeat(n),
                ") x".repeat(n)
            )
        }),
        s("IN subqueries", Postgresql, |n| {
            format!(
                "select 1 from t where a in {}1{}",
                "(select a from t where a in ".repeat(n),
                ")".repeat(n)
            )
        }),
        s("EXISTS subqueries", Postgresql, |n| {
            format!(
                "select 1 from t where {}1 = 1{}",
                "exists (select 1 from t where ".repeat(n),
                ")".repeat(n)
            )
        }),
        s("scalar subqueries", Postgresql, |n| {
            format!("select {}1{}", "(select ".repeat(n), " from t)".repeat(n))
        }),
        s("UPDATE SET subqueries", Tsql, |n| {
            format!(
                "update t set a = {}1{}",
                "(select a from t where b = ".repeat(n),
                ")".repeat(n)
            )
        }),
        s("joined derived tables", Postgresql, |n| {
            format!(
                "select * from t {}t{}",
                "join (select * from t join ".repeat(n),
                " on 1 = 1) x on 1 = 1".repeat(n)
            )
        }),
        s("UNION subqueries", Postgresql, |n| {
            format!(
                "select * from {}t{}",
                "(select 1 a union all select * from ".repeat(n),
                ") x".repeat(n)
            )
        }),
        s("function calls", Postgresql, |n| {
            format!("select {}1{}", "f(".repeat(n), ")".repeat(n))
        }),
        s("OVER clauses", Postgresql, |n| {
            format!(
                "select {}1{}",
                "sum(x) over (partition by ".repeat(n),
                ")".repeat(n)
            )
        }),
        s("boolean groups", Postgresql, |n| {
            format!(
                "select 1 from t where {}a = 1{}",
                "(b = 1 or ".repeat(n),
                ")".repeat(n)
            )
        }),
        s("IN lists", Postgresql, |n| {
            format!(
                "select 1 from t where a in {}1{}",
                "(1, ".repeat(n),
                ")".repeat(n)
            )
        }),
        s("VALUES tuples", Postgresql, |n| {
            format!(
                "insert into t values {}1{}",
                "(1, ".repeat(n),
                ")".repeat(n)
            )
        }),
        s("CASE", Postgresql, |n| {
            format!(
                "select {}1{}",
                "case when a = 1 then ".repeat(n),
                " end".repeat(n)
            )
        }),
        s("CASE in ELSE", Postgresql, |n| {
            format!(
                "select {}1{}",
                "case when a = 1 then 2 else ".repeat(n),
                " end".repeat(n)
            )
        }),
        s("T-SQL BEGIN blocks", Tsql, |n| {
            format!("{}select 1;{}", "begin ".repeat(n), " end".repeat(n))
        }),
        s("T-SQL IF without BEGIN", Tsql, |n| {
            format!("{}select 1", "if @a = 1 ".repeat(n))
        }),
        s("T-SQL IF BEGIN", Tsql, |n| {
            format!(
                "{}select 1;{}",
                "if @a = 1 begin ".repeat(n),
                " end".repeat(n)
            )
        }),
        s("T-SQL WHILE", Tsql, |n| {
            format!(
                "{}select 1;{}",
                "while @a = 1 begin ".repeat(n),
                " end".repeat(n)
            )
        }),
        s("PL/SQL LOOP", Oracle, |n| {
            format!("{} null; {}", "loop ".repeat(n), "end loop; ".repeat(n))
        }),
        s("PL/SQL IF", Oracle, |n| {
            format!(
                "{} select 1; {}",
                "if a then ".repeat(n),
                "end if; ".repeat(n)
            )
        }),
        s("unclosed parentheses", Postgresql, |n| {
            format!("select {}1", "(".repeat(n))
        }),
    ]
}

#[test]
fn every_nesting_shape_formats_at_the_limit_and_declines_past_it() {
    for shape in shapes() {
        let p = prefs(shape.dialect);
        for n in [L - 1, L] {
            let sql = (shape.build)(n);
            let report = format_sql_report(&sql, &p, None);
            assert_eq!(report.declined, None, "{} at {n}", shape.name);
            assert_ne!(report.output, sql, "{} at {n} was not laid out", shape.name);
        }
        let sql = (shape.build)(L + 1);
        let report = format_sql_report(&sql, &p, None);
        match report.declined {
            Some(FormatDecline::TooDeep {
                depth,
                limit,
                offset,
            }) => {
                assert_eq!(depth, L + 1, "{}", shape.name);
                assert_eq!(limit, L, "{}", shape.name);
                assert!(offset < sql.len(), "{}", shape.name);
            }
            other => panic!("{} at {}: {other:?}", shape.name, L + 1),
        }
        assert_eq!(
            report.output, sql,
            "{}: declined input comes back as is",
            shape.name
        );
    }
}

#[test]
fn every_nesting_shape_at_the_limit_fits_a_one_megabyte_stack() {
    // A Windows main thread and a WebAssembly module get 1 MB. This test
    // runs unoptimized, which needs about twice the stack of a release
    // build, so it is the harder case: the worst shape (nested IN / EXISTS
    // subqueries) used about 400 KB at the limit when measured.
    for shape in shapes() {
        let sql = (shape.build)(L);
        let p = prefs(shape.dialect);
        let name = shape.name;
        let declined = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || format_sql_report(&sql, &p, None).declined)
            .expect("spawn")
            .join()
            .unwrap_or_else(|_| panic!("{name} panicked"));
        assert_eq!(declined, None, "{name}");
    }
}

#[test]
fn a_hundred_thousand_levels_are_declined_quickly_and_without_recursion() {
    // Deep enough to overflow any stack had the formatter started on it.
    for shape in shapes() {
        let sql = (shape.build)(100_000);
        let p = prefs(shape.dialect);
        let name = shape.name;
        let report = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || format_sql_report(&sql, &p, None))
            .expect("spawn")
            .join()
            .unwrap_or_else(|_| panic!("{name} panicked"));
        assert!(
            matches!(report.declined, Some(FormatDecline::TooDeep { .. })),
            "{name}: {:?}",
            report.declined
        );
    }
}

#[test]
fn the_offset_points_at_the_opener_that_went_past_the_limit() {
    let sql = format!("select {}1{}", "(".repeat(L + 5), ")".repeat(L + 5));
    let report = format_sql_report(&sql, &prefs(SqlDialect::Postgresql), None);
    assert_eq!(
        report.declined,
        Some(FormatDecline::TooDeep {
            depth: L + 5,
            limit: L,
            offset: "select ".len() + L,
        })
    );
    // A block indent counts too: the innermost BEGIN sits at L levels, and
    // the statement in its body (the line after it) is the first past L.
    let sql = format!(
        "{}select 1;{}",
        "begin\n".repeat(L + 1),
        "\nend".repeat(L + 1)
    );
    let Some(FormatDecline::TooDeep { offset, depth, .. }) =
        format_sql_report(&sql, &prefs(SqlDialect::Tsql), None).declined
    else {
        panic!("not declined");
    };
    assert_eq!(depth, L + 1);
    assert_eq!(line_column(&sql, offset), (L + 2, 1));
}

#[test]
fn levels_of_different_kinds_add_up() {
    // Each repetition opens a CASE and the parentheses of an EXISTS.
    let build = |n: usize| {
        format!(
            "select {}1{}",
            "case when exists (select 1 from t where a = ".repeat(n),
            ") then 1 end".repeat(n)
        )
    };
    let p = prefs(SqlDialect::Postgresql);
    assert_eq!(format_sql_report(&build(L / 2), &p, None).declined, None);
    assert!(matches!(
        format_sql_report(&build(L / 2 + 1), &p, None).declined,
        Some(FormatDecline::TooDeep { depth, .. }) if depth == L + 2
    ));
}

#[test]
fn smaller_limits_apply_and_the_same_sql_passes_under_the_defaults() {
    let sql = "select (((1))) from t";
    let p = prefs(SqlDialect::Postgresql);
    let tight = FormatLimits {
        max_depth: 2,
        ..FormatLimits::DEFAULT
    };
    assert!(matches!(
        format_sql_report_with_limits(sql, &p, None, tight).declined,
        Some(FormatDecline::TooDeep {
            depth: 3,
            limit: 2,
            offset: 9
        })
    ));
    let exact = FormatLimits {
        max_depth: 3,
        ..FormatLimits::DEFAULT
    };
    assert_eq!(
        format_sql_report_with_limits(sql, &p, None, exact).declined,
        None
    );
    assert_eq!(format_sql_report(sql, &p, None).declined, None);
}

#[test]
fn long_chains_are_not_nesting() {
    // Long, flat constructs must never count as depth.
    let n = 2_000;
    let p = prefs(SqlDialect::Tsql);
    let join = |sep: &str, f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<Vec<_>>().join(sep);
    let cases = [
        format!(
            "select 1 from t where {}",
            join(" and ", &|i| format!("a{i} = {i}"))
        ),
        format!(
            "select 1 from t where {}",
            join(" or ", &|i| format!("(a{i} = {i})"))
        ),
        format!("select {}", join(" + ", &|i| format!("'s{i}'"))),
        join(" union all ", &|i| format!("select {i} from t")),
        format!(
            "with {} select 1",
            join(", ", &|i| format!("c{i} as (select {i} a)"))
        ),
        format!(
            "select case {} end",
            join(" ", &|i| format!("when a = {i} then {i}"))
        ),
        format!(
            "if @a = 0 select 0 {}",
            join(" ", &|i| format!("else if @a = {i} select {i}"))
        ),
        format!("begin {} end", "begin select 1; end ".repeat(n)),
        "select 1;\n".repeat(n),
    ];
    for sql in cases {
        let report = format_sql_report(&sql, &p, None);
        assert_eq!(report.declined, None, "{}", &sql[..60.min(sql.len())]);
    }
}

#[test]
fn deep_sql_inside_formatter_off_is_kept_without_a_decline() {
    let deep = format!("select {}1{}", "(".repeat(L + 10), ")".repeat(L + 10));
    let sql = format!("-- formatter:off\n{deep};\n-- formatter:on\nselect   2");
    let report = format_sql_report(&sql, &prefs(SqlDialect::Postgresql), None);
    assert_eq!(report.declined, None);
    assert!(report.output.contains(&deep));
    assert!(report.output.ends_with("2"), "{}", report.output);
}

// ---------------------------------------------------------------------------
// Input and output size
// ---------------------------------------------------------------------------

#[test]
fn input_larger_than_the_limit_is_declined_before_any_work() {
    let p = prefs(SqlDialect::AutoDetect);
    let limits = FormatLimits {
        max_bytes: 100,
        ..FormatLimits::DEFAULT
    };
    let fits = format!("select {}", "a".repeat(93));
    assert_eq!(fits.len(), 100);
    assert_eq!(
        format_sql_report_with_limits(&fits, &p, None, limits).declined,
        None
    );
    let over = format!("{fits} ");
    let report = format_sql_report_with_limits(&over, &p, None, limits);
    assert_eq!(
        report.declined,
        Some(FormatDecline::TooLarge {
            bytes: 101,
            limit: 100
        })
    );
    assert_eq!(report.output, over);
    // Even SQL that would not lex is refused for its size first.
    let broken = format!("select '{}", "x".repeat(200));
    assert!(matches!(
        format_sql_report_with_limits(&broken, &p, None, limits).declined,
        Some(FormatDecline::TooLarge { .. })
    ));
}

#[test]
fn the_real_size_limit_turns_away_a_script_one_byte_over_it() {
    let script = "select 1;\n".repeat(MAX_INPUT_BYTES / 10 + 1);
    assert!(script.len() > MAX_INPUT_BYTES);
    let started = std::time::Instant::now();
    let report = format_sql_report(&script, &prefs(SqlDialect::AutoDetect), None);
    assert_eq!(
        report.declined,
        Some(FormatDecline::TooLarge {
            bytes: script.len(),
            limit: MAX_INPUT_BYTES
        })
    );
    assert_eq!(report.output.len(), script.len());
    // Nothing was lexed or laid out (generous for a loaded CI machine).
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn output_larger_than_the_limit_is_declined_with_its_exact_size() {
    let sql = format!(
        "select 1 from t where a in {}1{}",
        "(select a from t where a in ".repeat(20),
        ")".repeat(20)
    );
    let p = prefs(SqlDialect::Postgresql);
    let full = format_sql_report(&sql, &p, None);
    assert_eq!(full.declined, None);
    let len = full.output.len();
    assert!(len > sql.len() * 5, "indentation grows it: {len}");
    let at = FormatLimits {
        max_output_bytes: len,
        ..FormatLimits::DEFAULT
    };
    assert_eq!(
        format_sql_report_with_limits(&sql, &p, None, at).output,
        full.output
    );
    let under = FormatLimits {
        max_output_bytes: len - 1,
        ..FormatLimits::DEFAULT
    };
    let report = format_sql_report_with_limits(&sql, &p, None, under);
    assert_eq!(
        report.declined,
        Some(FormatDecline::OutputTooLarge {
            bytes: len,
            limit: len - 1
        })
    );
    assert_eq!(report.output, sql);
}

#[test]
fn output_size_is_exact_for_tabs_blank_lines_and_aligned_comments() {
    let sql = "select a, -- one\n  bb -- two\nfrom t;\n\n\nselect (select 1 from u) x from v where x in (select 1)";
    for p in [
        SqlFormattingPreferences {
            indent_style: IndentStyle::Tabs,
            use_editor_indentation: false,
            ..prefs(SqlDialect::Postgresql)
        },
        SqlFormattingPreferences {
            comment_style: CommentStyle::Align,
            max_consecutive_blank_lines_raw: 2,
            ..prefs(SqlDialect::Postgresql)
        },
    ] {
        let len = format_sql_report(sql, &p, None).output.len();
        let exact = FormatLimits {
            max_output_bytes: len,
            ..FormatLimits::DEFAULT
        };
        assert_eq!(
            format_sql_report_with_limits(sql, &p, None, exact).declined,
            None
        );
        let short = FormatLimits {
            max_output_bytes: len - 1,
            ..FormatLimits::DEFAULT
        };
        assert_eq!(
            format_sql_report_with_limits(sql, &p, None, short).declined,
            Some(FormatDecline::OutputTooLarge {
                bytes: len,
                limit: len - 1
            })
        );
    }
}

#[test]
fn output_size_counts_crlf_line_breaks() {
    let sql = "select a,\r\n b from t\r\nwhere x in (select y from u);\r\nselect c\r\nfrom v;\r\n";
    let p = SqlFormattingPreferences {
        keep_short_queries_on_one_line: false,
        ..prefs(SqlDialect::Postgresql)
    };
    let out = format_sql_report(sql, &p, None).output;
    assert!(out.contains("\r\n"), "{out:?}");
    let len = out.len();
    let short = FormatLimits {
        max_output_bytes: len - 1,
        ..FormatLimits::DEFAULT
    };
    assert_eq!(
        format_sql_report_with_limits(sql, &p, None, short).declined,
        Some(FormatDecline::OutputTooLarge {
            bytes: len,
            limit: len - 1
        })
    );
}

// ---------------------------------------------------------------------------
// measure_nesting
// ---------------------------------------------------------------------------

fn depth_of(sql: &str, dialect: Dialect) -> usize {
    measure_nesting(&script_tokens(sql, dialect), 0, usize::MAX).depth
}

#[test]
fn nesting_ignores_parentheses_in_strings_comments_and_quoted_names() {
    let d = Dialect::Postgres;
    assert_eq!(
        depth_of("select '((((' , \"(((\" /* (((( */ -- ((((\n", d),
        0
    );
    assert_eq!(depth_of("select 1", d), 0);
    assert_eq!(depth_of("select (1), (2), ((3))", d), 2);
}

#[test]
fn nesting_end_closes_case_and_its_tail_word_opens_nothing() {
    let d = Dialect::MySql;
    // `END CASE` closes the CASE statement; the CASE after END is not new.
    assert_eq!(
        depth_of(
            "case x when 1 then select 1; end case; case y when 2 then select 2; end case;",
            d
        ),
        1
    );
    // An END with nothing open (a BEGIN block's) is harmless.
    assert_eq!(depth_of("begin select 1; end; end; select (1)", d), 1);
    // A `)` closes a CASE left open inside its parentheses.
    assert_eq!(
        depth_of("select (case when a then 1) , (case when b then 2)", d),
        2
    );
    // Stray `)` never goes below zero.
    assert_eq!(depth_of("select 1))) , (2)", d), 1);
    // `END IF` / `END LOOP` / `END TRY` tails.
    assert_eq!(
        depth_of("end if; end loop; end try; end catch; select (1)", d),
        1
    );
}

#[test]
fn nesting_reports_where_it_first_went_past_the_limit() {
    let sql = "select ((1)), (((2)))";
    let n = measure_nesting(&script_tokens(sql, Dialect::Postgres), 0, 2);
    assert_eq!(n.depth, 3);
    assert_eq!(n.over_at, Some(sql.find("(((").unwrap() + 2));
    let within = measure_nesting(&script_tokens(sql, Dialect::Postgres), 0, 3);
    assert_eq!(within.over_at, None);
    // A base already past the limit points at the first token.
    let based = measure_nesting(&script_tokens("  select 1", Dialect::Postgres), 5, 4);
    assert_eq!(based.depth, 5);
    assert_eq!(based.over_at, Some(2));
}

#[test]
fn check_format_limits_matches_the_formatter() {
    let limits = FormatLimits {
        max_depth: 3,
        max_bytes: 40,
        ..FormatLimits::DEFAULT
    };
    assert_eq!(
        check_format_limits("select ((1))", Dialect::Postgres, limits),
        None
    );
    assert_eq!(
        check_format_limits("select ((((1))))", Dialect::Postgres, limits),
        Some(FormatDecline::TooDeep {
            depth: 4,
            limit: 3,
            offset: 10
        })
    );
    let big = "x".repeat(41);
    assert_eq!(
        check_format_limits(&big, Dialect::Postgres, limits),
        Some(FormatDecline::TooLarge {
            bytes: 41,
            limit: 40
        })
    );
}

// ---------------------------------------------------------------------------
// A stray `)` no longer throws the whole format away
// ---------------------------------------------------------------------------

#[test]
fn a_stray_closing_parenthesis_is_kept_and_the_rest_still_formats() {
    let p = prefs(SqlDialect::Postgresql);
    for sql in [
        "select 1) from t where a = f(b)",
        "select a from t) x where b in (1, 2)",
        ")) select 1",
        "select (1))) , count(*) from t",
    ] {
        let report = format_sql_report(sql, &p, None);
        assert_eq!(report.declined, None, "{sql}");
        let again = format_sql_report(&report.output, &p, None);
        assert_eq!(again.output, report.output, "not idempotent: {sql}");
    }
    let out = format_sql_report("select 1) from t where a = f(b)", &p, None).output;
    assert!(out.contains("FROM") && out.contains("f(b)"), "{out}");
}

// ---------------------------------------------------------------------------
// Panic guard
// ---------------------------------------------------------------------------

#[test]
fn catching_report_matches_the_plain_report() {
    for (sql, dialect) in [
        ("select a,b from t where x=1", SqlDialect::AutoDetect),
        ("select 'open", SqlDialect::Postgresql),
        ("", SqlDialect::Tsql),
    ] {
        let p = prefs(dialect);
        assert_eq!(
            format_sql_report_catching(sql, &p, None),
            format_sql_report(sql, &p, None)
        );
    }
}

#[test]
fn a_panic_inside_the_formatter_becomes_an_internal_decline() {
    let sql = "select [a] from t";
    let p = prefs(SqlDialect::AutoDetect);
    let report = catch_format_panic(sql, &p, || panic!("formatter bug"));
    assert_eq!(report.declined, Some(FormatDecline::Internal));
    assert_eq!(report.output, sql);
    assert_eq!(report.dialect, Dialect::SqlServer);
    // Too large to sniff: the setting's own dialect.
    let big = " ".repeat(MAX_INPUT_BYTES + 1);
    let report = catch_format_panic(&big, &p, || panic!("formatter bug"));
    assert_eq!(report.dialect, Dialect::Postgres);
}

#[test]
fn decline_kinds() {
    let deep = FormatDecline::TooDeep {
        depth: 9,
        limit: 8,
        offset: 0,
    };
    let large = FormatDecline::TooLarge { bytes: 2, limit: 1 };
    let output = FormatDecline::OutputTooLarge { bytes: 2, limit: 1 };
    for d in [deep, large, output] {
        assert!(d.is_limit() && !d.is_bug(), "{d:?}");
    }
    for d in [FormatDecline::SafetyCheck, FormatDecline::Internal] {
        assert!(d.is_bug() && !d.is_limit(), "{d:?}");
    }
    let lex = FormatDecline::LexError {
        kind: crate::sqllex::LexErrorKind::IllegalCharacter,
        offset: 0,
    };
    for d in [lex, FormatDecline::Empty] {
        assert!(!d.is_bug() && !d.is_limit(), "{d:?}");
    }
}

// ---------------------------------------------------------------------------
// Descriptions
// ---------------------------------------------------------------------------

#[test]
fn line_column_counts_characters_and_clamps() {
    let text = "ab\ncé d\n";
    assert_eq!(line_column(text, 0), (1, 1));
    assert_eq!(line_column(text, 2), (1, 3));
    assert_eq!(line_column(text, 3), (2, 1));
    // After the two-byte `é`: column counts characters.
    assert_eq!(line_column(text, 6), (2, 3));
    // Inside `é` rounds down to its start.
    assert_eq!(line_column(text, 5), (2, 2));
    assert_eq!(line_column(text, 999), (3, 1));
}

#[test]
fn human_size_reads_naturally() {
    assert_eq!(human_size(0), "0 bytes");
    assert_eq!(human_size(1023), "1023 bytes");
    assert_eq!(human_size(1024), "1 KB");
    assert_eq!(human_size(1536), "1.5 KB");
    assert_eq!(human_size(MAX_INPUT_BYTES), "10 MB");
    assert_eq!(human_size(MAX_OUTPUT_BYTES), "64 MB");
    assert_eq!(human_size(16_049_798), "15.3 MB");
    assert_eq!(human_size(1_280_130_025), "1.2 GB");
}

#[test]
fn every_decline_is_described_in_plain_words() {
    use crate::sqllex::LexErrorKind::*;
    let input = "select 1\nfrom t where a = 'open";
    let quote = input.find('\'').unwrap();
    let cases: Vec<(FormatDecline, &[&str])> = vec![
        (
            FormatDecline::LexError {
                kind: UnterminatedString,
                offset: quote,
            },
            &["string literal that is never closed", "line 2, column 18"],
        ),
        (
            FormatDecline::LexError {
                kind: UnterminatedQuotedIdent,
                offset: 0,
            },
            &["quoted name", "line 1, column 1"],
        ),
        (
            FormatDecline::LexError {
                kind: UnterminatedBlockComment,
                offset: 0,
            },
            &["/* comment"],
        ),
        (
            FormatDecline::LexError {
                kind: IllegalCharacter,
                offset: 9,
            },
            &["character this dialect does not allow", "line 2, column 1"],
        ),
        (FormatDecline::Empty, &["no SQL"]),
        (
            FormatDecline::SafetyCheck,
            &["safety check", "bug", "report"],
        ),
        (
            FormatDecline::TooDeep {
                depth: 412,
                limit: 150,
                offset: 9,
            },
            &["412 levels", "past 150 at line 2, column 1", "stops at 150"],
        ),
        (
            FormatDecline::TooLarge {
                bytes: 16_049_798,
                limit: MAX_INPUT_BYTES,
            },
            &["15.3 MB", "at most 10 MB"],
        ),
        (
            FormatDecline::OutputTooLarge {
                bytes: 1_280_130_025,
                limit: MAX_OUTPUT_BYTES,
            },
            &["1.2 GB", "stops at 64 MB", "nesting"],
        ),
        (FormatDecline::Internal, &["unexpected", "bug", "report"]),
    ];
    for (decline, needles) in cases {
        let text = describe_decline(input, &decline);
        for needle in needles {
            assert!(
                text.contains(needle),
                "{decline:?}: {text:?} lacks {needle:?}"
            );
        }
        assert!(text.ends_with('.'), "{text}");
    }
}

#[test]
fn a_real_decline_describes_where_it_happened() {
    let sql = format!(
        "select 1;\nselect {}1{}",
        "(".repeat(L + 1),
        ")".repeat(L + 1)
    );
    let p = prefs(SqlDialect::Postgresql);
    let decline = format_sql_report(&sql, &p, None).declined.unwrap();
    let text = describe_decline(&sql, &decline);
    assert!(text.contains(&format!("nests {} levels", L + 1)), "{text}");
    assert!(
        text.contains(&format!("at line 2, column {}", "select ".len() + L + 1)),
        "{text}"
    );
}
