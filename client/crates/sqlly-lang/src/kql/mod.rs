//! Kusto Query Language (KQL) layer: the lexer, statement and pipeline
//! structure, the pipeline debugger's safe prefix planner, dynamic JSON path
//! expressions, and the SQL-to-KQL translator. Pure and dependency-free so
//! the editor, debugger and tests share one model of where stages begin.

pub mod debug_plan;
pub mod dialect;
pub mod directives;
pub mod format;
mod ingest_data;
pub mod join_detective;
pub mod json_path;
pub mod lexer;
pub mod lost_row;
pub mod outside;
pub mod paid_models;
pub mod pipeline;
pub mod queries;
pub mod reading;
pub mod request;
pub mod sql_to_kql;
pub mod strict;
mod tokens;
pub mod what_if;

#[cfg(test)]
mod fuzz {
    //! Random slices and splices of a corpus through every entry point: no
    //! input may panic (byte-range slicing, recursion, empty input).

    use super::debug_plan::{RequestMode, RequestOptions, build_stage_request, plan_debug};
    use super::format::{TimeRange, apply_time_range, detect_time_range, format_kql};
    use super::join_detective::{candidate_fixes, join_probes, parse_join};
    use super::json_path::{Literal, PathAction, generate, parse_viewer_path};
    use super::lost_row::{KeyProbeMode, KeySpec, explain_filter_failure, plan_lost_row};
    use super::sql_to_kql::translate_tsql;
    use super::what_if::{compare_requests, fork_stage, multiset_diff};

    const CORPUS: &[&str] = &[
        "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| summarize count() by Service\n| top 10 by count_",
        "let a = 5; set notruncation; T | join kind=leftouter (U | where s == 'x|y' | project k) on k | render timechart // c",
        "T | fork (take 1) (count) | evaluate python(typeof(*), 'x') | consume; .drop table T",
        "cluster('c').database('d').T | mv-expand d.items | extend r = rand() | take 5 ```multi|line```",
        "SELECT TOP 10 a, COUNT(DISTINCT b) AS n FROM dbo.T t LEFT JOIN U u ON t.k = u.k WHERE s LIKE '%x_[a-c]%' GROUP BY a HAVING COUNT(*) > 1 ORDER BY n DESC",
        "SELECT CASE WHEN a IS NULL THEN 'n' ELSE CAST(a AS varchar(10)) END, DATEADD(day, -1, GETDATE()), x + ' ' + y FROM [T] WHERE a NOT IN (1, 2) AND b BETWEEN '2024-01-01' AND '2024-02-01'",
        "SELECT * FROM (SELECT 1) x UNION SELECT @v; WITH c AS (SELECT 1) SELECT 'unterminated",
        "$.items[2][\"we \\\"ird\"]['k'][*].name",
        "é🎉 ü\r\n\t--/*[\"'`|;(){}",
        "A | join kind=inner hint.strategy=shuffle (B | where x) on $left.a == $right.b, c | lookup D on k",
        "let f = (n:int) { T | take n };\n\nf(2) // c\n| where Severity == 'Error' and n in (1, 2) or isnull(x)",
        "T | where ts > ago(1h) | where t between (datetime(2026-01-01) .. datetime(2026-01-02)) | project-rename k = id",
        "print d = dynamic({\"a\": [1, 2]}), s = ```x\n| y```, t = datetime(2026-01-01 10:00) // note",
    ];

    fn char_boundary(s: &str, mut i: usize) -> usize {
        i = i.min(s.len());
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    #[test]
    fn random_slices_never_panic() {
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let joined = CORPUS.join(" ");
        for _ in 0..4000 {
            let src = CORPUS[(next() % CORPUS.len() as u64) as usize];
            let base = if next() % 3 == 0 {
                joined.as_str()
            } else {
                src
            };
            let a = char_boundary(base, (next() % (base.len() as u64 + 1)) as usize);
            let b = char_boundary(base, (next() % (base.len() as u64 + 1)) as usize);
            let (a, b) = (a.min(b), a.max(b));
            let mut text = base[a..b].to_string();
            if next() % 4 == 0 {
                let other = CORPUS[(next() % CORPUS.len() as u64) as usize];
                let at = char_boundary(&text, (next() % (text.len() as u64 + 1)) as usize);
                text.insert_str(at, &other[..char_boundary(other, other.len() / 2)]);
            }
            let cursor = (next() % (text.len() as u64 + 2)) as usize;
            let plan = plan_debug(&text, cursor);
            for i in 0..plan.stages.len() + 1 {
                for mode in [
                    RequestMode::Preview { rows: 200 },
                    RequestMode::Count,
                    RequestMode::Schema,
                ] {
                    let opts = RequestOptions {
                        approved: true,
                        ..RequestOptions::with_defaults()
                    };
                    let _ = build_stage_request(&plan, &text, i, mode, &opts);
                }
            }
            let t = translate_tsql(&text);
            assert_eq!(
                t.kql.is_none(),
                t.verdict == super::sql_to_kql::Verdict::Unsupported
            );
            for m in &t.mappings {
                assert!(m.sql_range.end <= text.len() && m.sql_range.start <= m.sql_range.end);
            }
            let opts = RequestOptions::with_defaults();
            let key = KeySpec {
                column: "k".into(),
                value: Literal::String("v".into()),
            };
            let _ = plan_lost_row(&plan, &text, &key, KeyProbeMode::Count, &opts);
            let row = [
                ("Severity", Some(Literal::String("error".into()))),
                ("n", None),
            ];
            let _ = explain_filter_failure(&text, &row);
            for i in 0..plan.stages.len() {
                if let Ok(spec) = parse_join(&plan, &text, i) {
                    let _ = join_probes(&plan, &text, &spec, &opts);
                    let _ = candidate_fixes(&plan, &text, &spec, Some("ts"));
                }
                let candidate = &text[..char_boundary(&text, text.len() / 3)];
                for cand in ["where x > 1", candidate] {
                    if let Ok(script) = fork_stage(&text, &plan, i, cand) {
                        let _ = compare_requests(
                            &text,
                            &plan,
                            i,
                            &script,
                            &[RequestMode::Count],
                            &opts,
                        );
                    }
                }
            }
            if let Ok(out) = format_kql(&text) {
                assert_eq!(format_kql(&out), Ok(out.clone()), "{text:?}");
            }
            for at in [0, text.len() / 2, text.len()] {
                let _ = detect_time_range(&text, at);
                let _ = apply_time_range(&text, at, "ts", TimeRange::LastHour);
            }
            let rows: Vec<Vec<u8>> = text.bytes().map(|b| vec![b % 7, b % 3]).collect();
            let half = rows.len() / 2;
            let _ = multiset_diff(&rows[..half], &rows[half..], Some(&[0, 9]), 5);
            if let Some(segs) = parse_viewer_path(&text) {
                let _ = generate(
                    "C",
                    &segs,
                    &PathAction::Extend {
                        alias: None,
                        cast: None,
                    },
                );
            }
        }
    }
}
