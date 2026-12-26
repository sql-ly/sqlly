use super::*;
use crate::datacompare::proof::rules::BooleanWords;
use proptest::prelude::*;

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

fn enc(codec: &ColumnCodec, cell: CellValue) -> Option<String> {
    codec
        .encode(&cell)
        .unwrap()
        .value
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn s(text: &str) -> CellValue {
    CellValue::String(text.into())
}

const EXACT: TypeClass = TypeClass::Exact { scale: None };
const TEXT: TypeClass = TypeClass::Text { large: false };

/// One value as each server renders it, all of which must encode alike.
#[test]
fn numbers_agree_across_server_renderings() {
    let forms = [
        (Dialect::Oracle, s(".71")),
        (Dialect::Postgres, s("0.7100")),
        (Dialect::SqlServer, s("0.71")),
        (Dialect::MySql, s("00.710")),
        (Dialect::Oracle, s("7.1E-1")),
        (Dialect::Sqlite, CellValue::F64(0.71)),
    ];
    for (dialect, cell) in forms {
        assert_eq!(
            enc(&codec(dialect, EXACT, Kind::Number), cell).as_deref(),
            Some("0.71"),
            "{dialect:?}"
        );
    }
    let c = codec(Dialect::Oracle, EXACT, Kind::Number);
    assert_eq!(enc(&c, s("-.30")).as_deref(), Some("-0.3"));
    assert_eq!(enc(&c, s("-0.00")).as_deref(), Some("0"));
    assert_eq!(enc(&c, CellValue::I64(-7)).as_deref(), Some("-7"));
    assert_eq!(enc(&c, s("1e3")).as_deref(), Some("1000"));
    // More digits than a double holds must stay apart.
    assert_ne!(
        enc(&c, s("12345678901234567")),
        enc(&c, s("12345678901234568"))
    );
}

#[test]
fn unreadable_numbers_never_equal_a_number() {
    let c = codec(Dialect::Sqlite, EXACT, Kind::Number);
    assert_eq!(enc(&c, s("abc")).as_deref(), Some("!abc"));
    assert_eq!(enc(&c, s("")).as_deref(), Some("!"));
    assert_eq!(enc(&c, s("t")).as_deref(), Some("!t"));
}

#[test]
fn booleans_match_zero_and_one_only() {
    let boolean = codec(Dialect::Postgres, TypeClass::Boolean, Kind::Number);
    let number = codec(Dialect::Oracle, EXACT, Kind::Number);
    assert_eq!(
        enc(&boolean, CellValue::Bool(true)),
        enc(&number, CellValue::I64(1))
    );
    assert_eq!(enc(&boolean, CellValue::Bool(false)), enc(&number, s("0")));
    assert_ne!(
        enc(&boolean, CellValue::Bool(true)),
        enc(&number, CellValue::I64(5))
    );
}

#[test]
fn boolean_words_leave_other_words_different() {
    let mut c = codec(Dialect::Oracle, TEXT, Kind::BooleanWords);
    c.tolerances.boolean_words = Some(BooleanWords {
        yes: "Y".into(),
        no: "N".into(),
    });
    assert_eq!(enc(&c, s("Y  ")).as_deref(), Some("1"));
    assert_eq!(enc(&c, s("N")).as_deref(), Some("0"));
    assert_eq!(enc(&c, s("y")).as_deref(), Some("!y"));
}

#[test]
fn floats_compare_by_bits() {
    let c = codec(Dialect::Postgres, TypeClass::Float64, Kind::Float);
    let bits = |v: f64| CellValue::Bytes(v.to_be_bytes().to_vec());
    assert_eq!(enc(&c, bits(0.1)), enc(&c, CellValue::F64(0.1)));
    assert_ne!(
        enc(&c, bits(0.1)),
        enc(&c, CellValue::F64(0.1 + 1e-17 + 1e-16))
    );
    assert_eq!(enc(&c, bits(-0.0)), enc(&c, CellValue::F64(0.0)));
    let oracle = codec(Dialect::Oracle, TypeClass::Float64, Kind::Float);
    assert_eq!(enc(&c, bits(f64::NAN)), enc(&oracle, s("NaN")));
    // The form `read_expr` asks PostgreSQL for.
    assert_eq!(
        enc(&c, s("3fb999999999999a")),
        enc(&oracle, CellValue::F64(0.1))
    );
    assert!(c.encode(&s("0.1")).is_err(), "text is not the stored bits");
    let bytea = codec(
        Dialect::Postgres,
        TypeClass::Binary { large: true },
        Kind::Binary,
    );
    let blob = codec(
        Dialect::Oracle,
        TypeClass::Binary { large: true },
        Kind::Binary,
    );
    assert_eq!(
        enc(&bytea, s("00ff")),
        enc(&blob, CellValue::Bytes(vec![0, 255]))
    );
    // A real copied into a double keeps the real's exact value.
    let real = codec(Dialect::Postgres, TypeClass::Float32, Kind::Float);
    assert_eq!(
        enc(&real, CellValue::Bytes(1.1f32.to_be_bytes().to_vec())),
        enc(&c, CellValue::F64(f64::from(1.1f32)))
    );
    // Read as decimal, a real shows its own shortest digits.
    let decimal = codec(Dialect::SqlServer, TypeClass::Float32, Kind::Number);
    assert_eq!(
        enc(&decimal, CellValue::F64(f64::from(1.1f32))).as_deref(),
        Some("1.1")
    );
}

#[test]
fn text_is_compared_byte_for_byte() {
    let c = codec(Dialect::Postgres, TEXT, Kind::Text);
    for (a, b) in [
        ("a", "A"),
        ("a", "a "),
        ("a", "a\n"),
        ("a\r\n", "a\n"),
        ("\u{e9}", "e\u{301}"),
        ("ab\0cd", "ab"),
    ] {
        assert_ne!(enc(&c, s(a)), enc(&c, s(b)), "{a:?} {b:?}");
    }
    assert_ne!(enc(&c, s("")), enc(&c, CellValue::Null));
}

#[test]
fn fixed_length_padding() {
    let ten = TypeClass::Char { length: 10 };
    let mut oracle = codec(Dialect::Oracle, ten.clone(), Kind::Text);
    let mut mysql = codec(Dialect::MySql, ten, Kind::Text);
    let mut varchar = codec(Dialect::Postgres, TEXT, Kind::Text);
    // Fixed against variable: the padding is stored data and must survive.
    for c in [&mut oracle, &mut mysql, &mut varchar] {
        c.fixed_char = FixedChar::One;
    }
    let padded = s("AB        ");
    assert_eq!(enc(&oracle, padded.clone()), enc(&mysql, s("AB")));
    assert_eq!(enc(&oracle, padded.clone()), enc(&varchar, padded.clone()));
    assert_ne!(enc(&oracle, padded.clone()), enc(&varchar, s("AB")));
    // Unless the user says it does not matter.
    for c in [&mut oracle, &mut varchar] {
        c.tolerances.ignore_char_padding = true;
    }
    assert_eq!(enc(&oracle, padded.clone()), enc(&varchar, s("AB")));
    assert!(oracle.encode(&padded).unwrap().tolerated);
    assert!(!varchar.encode(&s("AB")).unwrap().tolerated);
    // Fixed against fixed: only the padding may differ.
    for c in [&mut oracle, &mut mysql] {
        c.fixed_char = FixedChar::Both;
        c.tolerances = Tolerances::default();
    }
    assert_eq!(enc(&oracle, padded), enc(&mysql, s("AB")));
    assert_ne!(enc(&oracle, s("          ")), enc(&mysql, CellValue::Null));
    assert_eq!(enc(&oracle, s("          ")), enc(&mysql, s("")));
}

#[test]
fn empty_text_equals_null_only_when_allowed() {
    let mut c = codec(Dialect::Postgres, TEXT, Kind::Text);
    assert_eq!(enc(&c, s("")).as_deref(), Some(""));
    c.tolerances.empty_text_is_null = true;
    let encoded = c.encode(&s("")).unwrap();
    assert_eq!((encoded.value, encoded.tolerated), (None, true));
    assert_eq!(enc(&c, s(" ")).as_deref(), Some(" "));
}

#[test]
fn timestamps_agree_whatever_the_precision_printed() {
    let c = codec(Dialect::Oracle, TypeClass::Timestamp, Kind::Timestamp);
    let want = Some("2024-02-29 13:05:06.120000000".to_string());
    for form in [
        "2024-02-29 13:05:06.12",
        "2024-02-29T13:05:06.120000",
        " 2024-02-29 13:05:06.120000000",
    ] {
        assert_eq!(enc(&c, s(form)), want, "{form}");
    }
    assert_eq!(
        enc(&c, s("2024-02-29")).as_deref(),
        Some("2024-02-29 00:00:00.000000000")
    );
    // A lost microsecond is a difference.
    assert_ne!(
        enc(&c, s("2024-02-29 13:05:06.120001")),
        enc(&c, s("2024-02-29 13:05:06.12"))
    );
    // A zero date is a value of its own, never NULL.
    assert!(enc(&c, s("0000-00-00 00:00:00.000000")).is_some());
    assert_eq!(enc(&c, s("!infinity")).as_deref(), Some("!infinity"));
}

#[test]
fn an_assumed_zone_turns_local_times_into_instants() {
    let mut local = codec(Dialect::Postgres, TypeClass::Timestamp, Kind::ZonedInstant);
    local.zone = Some(chrono_tz::Europe::Paris);
    let utc = codec(
        Dialect::MySql,
        TypeClass::Instant {
            keeps_offset: false,
        },
        Kind::ZonedInstant,
    );
    assert_eq!(
        enc(&local, s("2024-07-01 12:00:00")),
        enc(&utc, s("2024-07-01 10:00:00"))
    );
    assert_eq!(
        enc(&local, s("2024-01-01 12:00:00")),
        enc(&utc, s("2024-01-01 11:00:00"))
    );
    // Never on the clock: not an instant, so never a match.
    let never = enc(&local, s("2024-03-31 02:30:00")).unwrap();
    assert!(never.starts_with('!'), "{never}");
}

#[test]
fn stored_offsets_count_only_when_both_sides_store_them() {
    let class = TypeClass::Instant { keeps_offset: true };
    let with = codec(
        Dialect::Oracle,
        class.clone(),
        Kind::Instant { offset: true },
    );
    let without = codec(Dialect::Oracle, class, Kind::Instant { offset: false });
    let (a, b) = (
        s("2024-01-01 10:00:00.000 +02:00"),
        s("2024-01-01 10:00:00.000 +00:00"),
    );
    assert_ne!(enc(&with, a.clone()), enc(&with, b.clone()));
    assert_eq!(enc(&without, a), enc(&without, b));
}

#[test]
fn rounding_carries_through_the_calendar() {
    let mut c = codec(Dialect::Oracle, TypeClass::Timestamp, Kind::Timestamp);
    c.tolerances.time_precision = Some(Digits {
        digits: 6,
        mode: Rounding::Round,
    });
    assert_eq!(
        enc(&c, s("2023-12-31 23:59:59.999999500")).as_deref(),
        Some("2024-01-01 00:00:00.000000000")
    );
    c.tolerances.time_precision = Some(Digits {
        digits: 0,
        mode: Rounding::Truncate,
    });
    assert_eq!(
        enc(&c, s("2023-12-31 23:59:59.9")).as_deref(),
        Some("2023-12-31 23:59:59.000000000")
    );
    let mut t = codec(Dialect::MySql, TypeClass::Time, Kind::Time);
    t.tolerances.time_precision = Some(Digits {
        digits: 0,
        mode: Rounding::Round,
    });
    assert_eq!(
        enc(&t, s("-100:59:59.5")).as_deref(),
        Some("-101:00:00.000000000")
    );
}

#[test]
fn uuids_agree_across_text_and_byte_forms() {
    let text = "6F9619FF-8B86-D011-B42D-00C04FC964FF";
    let id = uuid::Uuid::parse_str(text).unwrap();
    let mut c = codec(Dialect::Postgres, TypeClass::Uuid, Kind::Uuid);
    let want = enc(&c, s(&text.to_lowercase()));
    assert_eq!(enc(&c, s(text)), want);
    assert_eq!(enc(&c, s(&format!("{{{text}}}"))), want);
    assert_eq!(enc(&c, CellValue::Bytes(id.as_bytes().to_vec())), want);
    c.tolerances.uuid_byte_order = UuidByteOrder::SqlServer;
    assert_eq!(enc(&c, CellValue::Bytes(id.to_bytes_le().to_vec())), want);
    // MySQL: UUID_TO_BIN(x, 1) stores time_hi, time_mid, time_low.
    c.tolerances.uuid_byte_order = UuidByteOrder::MysqlSwapped;
    let b = id.as_bytes();
    let swapped = [&b[6..8], &b[4..6], &b[0..4], &b[8..]].concat();
    assert_eq!(enc(&c, CellValue::Bytes(swapped)), want);
    assert_eq!(enc(&c, s("not a uuid")).as_deref(), Some("!not a uuid"));
}

#[test]
fn json_is_compared_by_content() {
    let c = codec(Dialect::Postgres, TypeClass::Json, Kind::Json);
    assert_eq!(
        enc(&c, s(r#"{"b": [1.0, 2e2], "a": "\u00e9"}"#)),
        enc(&c, s("{\"a\":\"é\",\"b\":[1,200]}"))
    );
    for (a, b) in [
        ("[1,2]", "[2,1]"),
        ("1", "\"1\""),
        ("null", "\"null\""),
        ("{\"a\":null}", "{}"),
        ("12345678901234567", "12345678901234568"),
    ] {
        assert_ne!(enc(&c, s(a)), enc(&c, s(b)), "{a} {b}");
    }
    assert!(enc(&c, s("{\"a\":1} x")).unwrap().starts_with('!'));
    assert!(enc(&c, s(&"[".repeat(100_000))).unwrap().starts_with('!'));
}

#[test]
fn values_the_driver_could_not_read_stop_the_table() {
    let c = codec(Dialect::Oracle, TEXT, Kind::Text);
    assert!(c.encode(&s("<ORA-22922: nonexistent LOB value>")).is_err());
    let pg = codec(Dialect::Postgres, TEXT, Kind::Text);
    assert!(pg.encode(&s("<ORA-22922: quoted in a log table>")).is_ok());
}

proptest! {
    /// Different integers never encode alike, equal ones always do.
    #[test]
    fn integers_are_exact(a in any::<i64>(), b in any::<i64>()) {
        let c = codec(Dialect::MySql, EXACT, Kind::Number);
        prop_assert_eq!(enc(&c, CellValue::I64(a)) == enc(&c, s(&b.to_string())), a == b);
    }

    /// Trailing zeros, leading zeros and exponents never change a decimal.
    #[test]
    fn decimal_spelling_is_irrelevant(
        negative in any::<bool>(), whole in "[0-9]{1,30}", fraction in "[0-9]{0,30}",
        zeros in 0usize..5, shift in -20i64..20,
    ) {
        let sign = if negative { "-" } else { "" };
        let c = codec(Dialect::Oracle, EXACT, Kind::Number);
        let plain = enc(&c, s(&format!("{sign}{whole}.{fraction}")));
        let zero = "0".repeat(zeros);
        prop_assert_eq!(&plain, &enc(&c, s(&format!("{sign}{zero}{whole}.{fraction}{zero}"))));
        // Moving the point and undoing it with an exponent is the same value.
        let digits = format!("{whole}{fraction}");
        let e = shift - fraction.len() as i64;
        let shifted = format!("{sign}{digits}{}e{}", "0".repeat(20), e - 20 - shift);
        prop_assert_eq!(&plain, &enc(&c, s(&shifted)));
        // Encoding is stable when applied to its own output.
        prop_assert_eq!(&plain, &enc(&c, s(plain.as_deref().unwrap())));
    }

    /// Any change of any digit is seen.
    #[test]
    fn a_changed_digit_is_a_changed_number(
        digits in "[1-9][0-9]{0,37}", at in any::<prop::sample::Index>(), add in 1u8..10,
    ) {
        let i = at.index(digits.len());
        let mut other = digits.clone().into_bytes();
        other[i] = (other[i] - b'0' + add) % 10 + b'0';
        let c = codec(Dialect::Postgres, EXACT, Kind::Number);
        prop_assert_ne!(enc(&c, s(&digits)), enc(&c, s(std::str::from_utf8(&other).unwrap())));
    }

    #[test]
    fn distinct_text_stays_distinct(a in ".{0,12}", b in ".{0,12}") {
        let c = codec(Dialect::Postgres, TEXT, Kind::Text);
        prop_assert_eq!(enc(&c, s(&a)) == enc(&c, s(&b)), a == b);
    }

    #[test]
    fn doubles_are_exact(a in any::<f64>(), b in any::<f64>()) {
        let c = codec(Dialect::Oracle, TypeClass::Float64, Kind::Float);
        let same = a == b || (a.is_nan() && b.is_nan());
        prop_assert_eq!(enc(&c, CellValue::F64(a)) == enc(&c, CellValue::F64(b)), same);
        // The server's shortest text reads back to the same bits.
        prop_assert_eq!(enc(&c, CellValue::F64(a)), enc(&c, s(&a.to_string())));
    }

    /// Rounding agrees with integer arithmetic.
    #[test]
    fn number_rounding_is_half_away_from_zero(n in -1_000_000_000i64..1_000_000_000) {
        let mut c = codec(Dialect::Oracle, EXACT, Kind::Number);
        c.tolerances.number_scale = Some(Digits { digits: 2, mode: Rounding::Round });
        let text = format!("{}{}.{:04}", if n < 0 { "-" } else { "" }, n.abs() / 10_000, n.abs() % 10_000);
        let cents = (n.abs() + 50) / 100 * n.signum();
        let want = format!("{}{}.{:02}", if cents < 0 { "-" } else { "" }, cents.abs() / 100, cents.abs() % 100);
        prop_assert_eq!(enc(&c, s(&text)), enc(&c, s(&want)));
    }
}
