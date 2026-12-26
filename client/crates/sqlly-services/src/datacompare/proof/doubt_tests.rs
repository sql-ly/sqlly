//! Values, columns and tables a careless check would call equal.

use sqlly_core::CellValue;

use super::canon::{ColumnCodec, FixedChar};
use super::catalog::columns_sql;
use super::doubt::{Doubt, DoubtAbout};
use super::reader::{counter_sql, open_writers_sql, place_sql};
use super::render;
use super::report::tests::{matched, report};
use super::report::{Outcome, Report, SideName, Verdict};
use super::rules::{Kind, Tolerances, pair_rule};
use super::sql::{hash_input, read_expr};
use super::types::{ColumnType, Dialect, TypeClass};

fn ty(dialect: Dialect, base: &str) -> ColumnType {
    ColumnType::new(dialect, base, Some(20), None, None)
}

fn codec(dialect: Dialect, class: TypeClass, kind: Kind) -> ColumnCodec {
    ColumnCodec {
        dialect,
        class,
        kind,
        fixed_char: FixedChar::Neither,
        is_key: false,
        tolerances: Tolerances::default(),
        zone: None,
    }
}

fn s(text: &str) -> CellValue {
    CellValue::String(text.into())
}

#[test]
fn a_type_without_an_exact_text_form_is_not_compared() {
    let none = Tolerances::default();
    for (dialect, names) in [
        (Dialect::SqlServer, &["vector", "clr type", "whatever"][..]),
        (
            Dialect::Postgres,
            &[
                "composite",
                "regclass",
                "box2d",
                "raster",
                "bytea[]",
                "timestamp with time zone[]",
                "app.thing",
            ],
        ),
        (Dialect::MySql, &["whatever"]),
        (
            Dialect::Oracle,
            &[
                "long",
                "bfile",
                "sdo_geometry",
                "urowid",
                "anydata",
                "my_type",
            ],
        ),
    ] {
        for name in names {
            let t = ty(dialect, name);
            assert!(
                pair_rule((dialect, &t), (dialect, &t), None, &none).is_err(),
                "{dialect:?} {name}"
            );
        }
    }
}

#[test]
fn types_with_an_exact_text_form_ask_for_that_form() {
    let none = Tolerances::default();
    for (dialect, name, needs) in [
        (Dialect::SqlServer, "sql_variant", "'BaseType'"),
        (Dialect::SqlServer, "geometry", "varbinary(max)"),
        (Dialect::SqlServer, "geography", "varbinary(max)"),
        (Dialect::SqlServer, "hierarchyid", "varbinary(max)"),
        (
            Dialect::Postgres,
            "double precision[]",
            "extra_float_digits",
        ),
        (Dialect::Postgres, "real[]", "extra_float_digits"),
        (Dialect::Postgres, "polygon", "extra_float_digits"),
        (Dialect::Postgres, "interval", "IntervalStyle"),
        (Dialect::Postgres, "daterange", "DateStyle"),
        (Dialect::Postgres, "money", "::numeric"),
        (Dialect::Postgres, "public.geometry", "::text"),
        (Dialect::Postgres, "integer[]", "::text"),
        (Dialect::MySql, "point", "HEX("),
        (Dialect::Oracle, "interval day(2) to second(6)", "TO_CHAR"),
    ] {
        let t = ty(dialect, name);
        assert!(
            pair_rule((dialect, &t), (dialect, &t), None, &none).is_ok(),
            "{dialect:?} {name}"
        );
        let sql = read_expr(dialect, &t, Kind::Text, "x");
        assert!(sql.contains(needs), "{dialect:?} {name}: {sql}");
    }
}

#[test]
fn a_value_the_server_could_not_render_stops_the_table() {
    for (class, kind) in [
        (TypeClass::Timestamp, Kind::Timestamp),
        (TypeClass::Date, Kind::Timestamp),
        (TypeClass::Other, Kind::Text),
    ] {
        let c = codec(Dialect::MySql, class, kind);
        assert!(c.encode(&s("!unrendered")).is_err(), "{kind:?}");
    }
    // The words themselves are ordinary text.
    let c = codec(Dialect::MySql, TypeClass::Text { large: false }, Kind::Text);
    assert!(c.encode(&s("!unrendered")).is_ok());
}

#[test]
fn empty_binary_is_never_null() {
    let mut c = codec(
        Dialect::Postgres,
        TypeClass::Binary { large: false },
        Kind::Binary,
    );
    c.tolerances.empty_text_is_null = true;
    let encoded = c.encode(&s("")).unwrap();
    assert_eq!(
        (encoded.value, encoded.tolerated),
        (Some(Vec::new()), false)
    );
}

#[test]
fn a_clock_time_that_happens_twice_equals_either_moment() {
    let side = |class| ColumnCodec {
        zone: Some(chrono_tz::Europe::Paris),
        tolerances: Tolerances {
            assume_time_zone: Some("Europe/Paris".into()),
            ..Tolerances::default()
        },
        ..codec(Dialect::Postgres, class, Kind::ZonedInstant)
    };
    let local = side(TypeClass::Timestamp);
    let utc = side(TypeClass::Instant {
        keeps_offset: false,
    });
    let twice = local.encode(&s("2024-10-27 02:30:00")).unwrap();
    for moment in ["2024-10-27 00:30:00", "2024-10-27 01:30:00"] {
        assert_eq!(
            utc.encode(&s(moment)).unwrap().value,
            twice.value,
            "{moment}"
        );
    }
    assert!(twice.tolerated, "the report counts it");
    for moment in ["2024-10-26 23:30:00", "2024-10-27 02:30:00"] {
        assert_ne!(
            utc.encode(&s(moment)).unwrap().value,
            twice.value,
            "{moment}"
        );
    }
    // Skipped by the clock change: no moment has this time.
    let never = local.encode(&s("2024-03-31 02:30:00")).unwrap();
    assert!(never.value.unwrap().starts_with(b"!"));
}

#[test]
fn a_server_checksum_cannot_hide_a_broken_character() {
    let text = ty(Dialect::SqlServer, "nvarchar");
    let sql = hash_input(Dialect::SqlServer, &text, Kind::Text, false, "x").unwrap();
    assert!(sql.contains("CASE WHEN"), "{sql}");
    // The national character set holds what the database's own may not.
    let text = ty(Dialect::Oracle, "nvarchar2");
    assert_eq!(
        hash_input(Dialect::Oracle, &text, Kind::Text, false, "x"),
        None
    );
}

#[test]
fn hidden_columns_and_all_schemas_are_listed() {
    let oracle = columns_sql(Dialect::Oracle, &[]);
    assert!(oracle.contains("user_generated"), "{oracle}");
    assert!(oracle.contains("oracle_maintained"), "{oracle}");
    assert!(!oracle.contains("CURRENT_SCHEMA"), "{oracle}");
    // A schema that only happens to be called cdc is the user's own.
    let mssql = columns_sql(Dialect::SqlServer, &[]);
    assert!(mssql.contains("is_cdc_enabled"), "{mssql}");
}

/// What detects a change must not need more rights than what merely lets a
/// run be resumed.
#[test]
fn the_counter_asks_for_less_than_the_place() {
    let counter = |dialect| counter_sql(dialect, "s", "t").unwrap();
    for (dialect, needs) in [
        (
            Dialect::SqlServer,
            &["create_date", "modify_date", "hobt_id", "SUM(p.rows)"][..],
        ),
        (Dialect::MySql, &["create_time"]),
        (Dialect::Postgres, &["pg_relation_filenode", "pg_inherits"]),
        (Dialect::Oracle, &["data_object_id"]),
    ] {
        let sql = counter(dialect);
        for part in needs {
            assert!(sql.contains(part), "{dialect:?} {part}: {sql}");
        }
    }
    let sql = counter(Dialect::SqlServer);
    for only_some_may in ["database_recovery_status", "dm_tran_locks", "sys.databases"] {
        assert!(!sql.contains(only_some_may), "{sql}");
    }
    assert!(!counter(Dialect::MySql).contains("INNODB_"));

    let place = |dialect| place_sql(dialect, "s", "t");
    assert!(place(Dialect::SqlServer)[0].contains("recovery_fork_guid"));
    let azure = &place(Dialect::SqlServer)[1];
    assert!(azure.contains("= 5") && !azure.contains("database_recovery_status"));
    // MySQL 5.7 has the table under its older name.
    let views = place(Dialect::MySql);
    assert!(views[0].contains(".INNODB_TABLES ") && views[1].contains(".INNODB_SYS_TABLES "));
    for covered in [Dialect::Postgres, Dialect::Oracle, Dialect::Sqlite] {
        assert!(place(covered).is_empty());
        assert_eq!(open_writers_sql(covered, "s", "t"), None);
    }
}

/// Text that depends on a setting is rendered under a setting of our own.
#[test]
fn no_session_setting_decides_how_a_value_reads() {
    for (name, setting) in [
        ("real[]", "set_config('extra_float_digits', '3', true)"),
        ("point", "set_config('extra_float_digits', '3', true)"),
        ("daterange", "set_config('DateStyle', 'ISO, YMD', true)"),
        ("tstzrange", "set_config('DateStyle', 'ISO, YMD', true)"),
        ("interval", "set_config('IntervalStyle', 'postgres', true)"),
    ] {
        let sql = read_expr(
            Dialect::Postgres,
            &ty(Dialect::Postgres, name),
            Kind::Text,
            "x",
        );
        assert!(sql.contains(setting), "{name}: {sql}");
    }
    let stamp = ty(Dialect::Oracle, "timestamp(6)");
    let sql = read_expr(Dialect::Oracle, &stamp, Kind::Timestamp, "x");
    assert!(sql.contains("NLS_CALENDAR=GREGORIAN"), "{sql}");
}

/// Every unknown, open and accepted, in every form the report takes.
#[test]
fn every_doubt_is_said_next_to_the_result() {
    for about in DoubtAbout::ALL {
        let detail = match about {
            DoubtAbout::Redaction => "GRANT SELECT ON SYS.REDACTION_POLICIES TO ME;",
            DoubtAbout::MissingTables => "HR, OE",
            _ => "",
        };
        let doubt = |accepted| Doubt {
            about,
            side: (about != DoubtAbout::Identity).then_some(SideName::Target),
            accepted,
            detail: detail.into(),
        };
        let mut open = matched();
        open.doubts = vec![doubt(false)];
        open.verdict = open.decide();
        assert_eq!(open.verdict, Verdict::NotChecked, "{about:?}");
        let r = report(vec![open]);
        assert_eq!(r.outcome, Outcome::NotProven, "{about:?}");
        for page in [render::text(&r), render::html(&r)] {
            assert!(!page.contains("ACCEPTED, NOT VERIFIED"), "{page}");
            assert!(page.contains(detail), "{page}");
        }

        let mut accepted = matched();
        accepted.doubts = vec![doubt(true)];
        let r = report(vec![accepted]);
        assert_eq!(r.outcome, Outcome::Matched, "{about:?}");
        let text = render::text(&r);
        let remark = text.lines().nth(1).unwrap();
        assert!(remark.starts_with("ACCEPTED, NOT VERIFIED"), "{text}");
        let page = render::html(&r);
        let (result, said) = (
            page.find("Everything in the plan matched").unwrap(),
            page.find("ACCEPTED, NOT VERIFIED").unwrap(),
        );
        assert!(said > result && said - result < 400, "{page}");
        assert_eq!(Report::from_json(&r.to_json()).unwrap(), r);
    }
}

/// Names, values and messages come from databases nobody vouches for.
#[test]
fn nothing_from_a_database_becomes_markup_in_the_report() {
    let bad = "<img src=x onerror=alert(1)>\"'&\u{202e}";
    let mut value = serde_json::to_value(report(vec![matched()])).unwrap();
    let mut different = serde_json::to_value(matched()).unwrap();
    different["counts"]["changed"] = 1.into();
    different["verdict"] = "different".into();
    different["skipped_source_columns"] = serde_json::json!([bad]);
    different["columns"][0]["masked"] = true.into();
    different["columns"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "source": bad, "target": bad, "source_type": bad, "target_type": bad,
            "kind": null, "incomparable": "no_exact_text",
        }));
    let shown = serde_json::json!({"text": bad, "length": 9, "shortened": true});
    different["examples"] = serde_json::json!([{
        "kind": "changed", "key": [shown],
        "cells": [{"column": bad, "source": shown, "target": shown}],
    }]);
    let mut failed = different.clone();
    failed["not_run"] = serde_json::json!({"reason": "failed", "message": bad});
    value["tables"] = serde_json::json!([different, failed]);
    // Every text of the report itself, wherever it is shown.
    for side in ["source", "target"] {
        for field in ["connection", "engine", "database", "server", "login"] {
            value[side][field] = bad.into();
        }
        value[side]["schemas_read"] = serde_json::json!([bad]);
    }
    value["doubts"] = serde_json::json!([
        {"about": "redaction", "side": "source", "detail": bad},
        {"about": "missing_tables", "side": "target", "detail": bad},
    ]);
    for field in [
        "produced_by",
        "plan_name",
        "plan_fingerprint",
        "started_at",
        "finished_at",
    ] {
        value[field] = bad.into();
    }
    let hostile: Report = serde_json::from_value(value).unwrap();
    let page = render::html(&hostile);
    assert!(page.matches("&lt;img").count() > 12, "{page}");
    assert!(
        !page.contains("<img") && !page.contains('\u{202e}'),
        "{page}"
    );
}
