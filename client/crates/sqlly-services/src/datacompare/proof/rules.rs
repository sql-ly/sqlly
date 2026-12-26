//! How a pair of columns is compared, and the tolerances a user may allow.
//!
//! Everything is strict unless a [`Tolerances`] field says otherwise. A
//! [`Conversion`] is different: it is the exact, lossless step needed because
//! the two engines store the same thing in different types, and it is always
//! listed in the report too.

use serde::{Deserialize, Serialize};

use super::types::{ColumnType, Dialect, TypeClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rounding {
    /// Half away from zero, what a cast does on the supported servers.
    #[default]
    Round,
    Truncate,
}

/// Compare only this many digits after the decimal point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Digits {
    pub digits: u8,
    #[serde(default)]
    pub mode: Rounding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UuidByteOrder {
    /// The bytes in the order the text form shows them (RFC 4122).
    #[default]
    Standard,
    /// SQL Server and .NET: the first three groups are little-endian.
    SqlServer,
    /// MySQL `UUID_TO_BIN(x, 1)`: time parts swapped for index locality.
    MysqlSwapped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LargeObjects {
    /// Read and compare every byte.
    #[default]
    Full,
    /// Leave them out. The table can then not be reported as matched.
    Skip,
}

/// Words standing for true and false in a text column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BooleanWords {
    pub yes: String,
    pub no: String,
}

/// Differences the user accepts. All off by default.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Tolerances {
    /// Numbers are compared after rounding to this many decimals.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number_scale: Option<Digits>,
    /// Times are compared after rounding to this many fractional digits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_precision: Option<Digits>,
    /// The zone a date-time without a zone was written in, for columns whose
    /// other side is a point in time (an IANA name such as `Europe/Paris`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assume_time_zone: Option<String>,
    /// Trailing spaces do not count when either side is fixed-length.
    pub ignore_char_padding: bool,
    /// Empty text equals NULL (Oracle stores them the same way).
    pub empty_text_is_null: bool,
    /// Letter case does not count when matching text keys.
    pub ignore_key_case: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boolean_words: Option<BooleanWords>,
    /// Byte order of UUIDs stored in binary columns.
    pub uuid_byte_order: UuidByteOrder,
    pub large_objects: LargeObjects,
}

/// How the values of one column pair are encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Exact decimal value. Booleans use it too, as 0 and 1.
    Number,
    /// The bits of a double.
    Float,
    Text,
    /// Text words mapped to 0 and 1.
    BooleanWords,
    Timestamp,
    /// UTC instant; the written offset is kept when both sides store it.
    Instant {
        offset: bool,
    },
    /// One side has no zone and is read in the assumed one.
    ZonedInstant,
    Time,
    Uuid,
    Binary,
    Json,
}

/// A lossless step taken because the types differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conversion {
    NumberAsBoolean,
    FloatAsDecimal,
    RealWidened,
    UuidAsText,
    UuidAsBytes,
    DateAsTimestamp,
    OffsetNotStored,
    JsonByContent,
    /// Both sides are fixed-length: the padding is not data.
    FixedPadding,
    ServerText,
    /// The user forced the comparison kind.
    Forced,
}

/// Why a pair of columns cannot be compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Incomparable {
    /// Nothing sensible relates the two types.
    Types,
    /// A date-time without a zone against a point in time.
    TimeZoneNeeded,
    /// Text against boolean with no words given.
    BooleanWordsNeeded,
    /// XML is reformatted by every server that stores it.
    Xml,
    /// The server has no text of this type that is known to be exact.
    NoExactText,
}

/// A comparison the user asked for in place of the automatic one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareAs {
    Text,
    Number,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairRule {
    pub kind: Kind,
    pub conversions: Vec<Conversion>,
}

fn rule(kind: Kind, conversions: &[Conversion]) -> Result<PairRule, Incomparable> {
    Ok(PairRule {
        kind,
        conversions: conversions.to_vec(),
    })
}

/// Decide how a source and a target column are compared.
pub fn pair_rule(
    source: (Dialect, &ColumnType),
    target: (Dialect, &ColumnType),
    forced: Option<CompareAs>,
    tolerances: &Tolerances,
) -> Result<PairRule, Incomparable> {
    use TypeClass as T;
    if [source.1, target.1].iter().any(|t| t.class == T::Opaque) {
        return Err(Incomparable::NoExactText);
    }
    if let Some(forced) = forced {
        let kind = match forced {
            CompareAs::Text => Kind::Text,
            CompareAs::Number => Kind::Number,
            CompareAs::Json => Kind::Json,
        };
        return rule(kind, &[Conversion::Forced]);
    }
    let (a, b) = (&source.1.class, &target.1.class);
    // The rules are symmetric: look each pair up once, in either order.
    let either = |f: &dyn Fn(&T, &T) -> bool| f(a, b) || f(b, a);

    match (a, b) {
        (T::Exact { .. }, T::Exact { .. }) | (T::Boolean, T::Boolean) => {
            return rule(Kind::Number, &[]);
        }
        (T::Float32, T::Float32) | (T::Float64, T::Float64) => return rule(Kind::Float, &[]),
        (T::Char { .. }, T::Char { .. }) => {
            return rule(Kind::Text, &[Conversion::FixedPadding]);
        }
        (T::Char { .. } | T::Text { .. }, T::Char { .. } | T::Text { .. }) => {
            return rule(Kind::Text, &[]);
        }
        (T::Timestamp, T::Timestamp) | (T::Date, T::Date) => return rule(Kind::Timestamp, &[]),
        (T::Time, T::Time) => return rule(Kind::Time, &[]),
        (T::Uuid, T::Uuid) => return rule(Kind::Uuid, &[]),
        (T::Binary { .. }, T::Binary { .. }) => return rule(Kind::Binary, &[]),
        (T::Json, T::Json) => return rule(Kind::Json, &[Conversion::JsonByContent]),
        (T::Instant { keeps_offset: x }, T::Instant { keeps_offset: y }) => {
            return if *x && *y {
                rule(Kind::Instant { offset: true }, &[])
            } else if x == y {
                rule(Kind::Instant { offset: false }, &[])
            } else {
                rule(
                    Kind::Instant { offset: false },
                    &[Conversion::OffsetNotStored],
                )
            };
        }
        (T::Xml, _) | (_, T::Xml) => return Err(Incomparable::Xml),
        _ => {}
    }
    if either(&|x, y| matches!((x, y), (T::Float32, T::Float64))) {
        return rule(Kind::Float, &[Conversion::RealWidened]);
    }
    if either(&|x, y| matches!((x, y), (T::Boolean, T::Exact { .. }))) {
        return rule(Kind::Number, &[Conversion::NumberAsBoolean]);
    }
    if either(&|x, y| matches!((x, y), (T::Float32 | T::Float64, T::Exact { .. }))) {
        return rule(Kind::Number, &[Conversion::FloatAsDecimal]);
    }
    if either(&|x, y| matches!((x, y), (T::Boolean, T::Char { .. } | T::Text { .. }))) {
        return if tolerances.boolean_words.is_some() {
            rule(Kind::BooleanWords, &[])
        } else {
            Err(Incomparable::BooleanWordsNeeded)
        };
    }
    if either(&|x, y| matches!((x, y), (T::Uuid, T::Char { .. } | T::Text { .. }))) {
        return rule(Kind::Uuid, &[Conversion::UuidAsText]);
    }
    // CHAR(36) holds UUIDs in MySQL. Text that is none is never equal to bytes.
    if either(&|x, y| matches!((x, y), (T::Uuid | T::Char { length: 36 }, T::Binary { .. }))) {
        return rule(Kind::Uuid, &[Conversion::UuidAsBytes]);
    }
    if either(&|x, y| matches!((x, y), (T::Date, T::Timestamp))) {
        return rule(Kind::Timestamp, &[Conversion::DateAsTimestamp]);
    }
    if either(&|x, y| matches!((x, y), (T::Timestamp, T::Instant { .. }))) {
        return if tolerances.assume_time_zone.is_some() {
            rule(Kind::ZonedInstant, &[])
        } else {
            Err(Incomparable::TimeZoneNeeded)
        };
    }
    if either(&|x, y| matches!((x, y), (T::Json, T::Text { .. }))) {
        return rule(Kind::Json, &[Conversion::JsonByContent]);
    }
    // A type with no meaning elsewhere can still be compared with itself on
    // the same engine, through a text of it that is known to be exact.
    if source.0 == target.0
        && matches!((a, b), (T::Other, T::Other))
        && source.1.declared == target.1.declared
    {
        return rule(Kind::Text, &[Conversion::ServerText]);
    }
    Err(Incomparable::Types)
}

impl Tolerances {
    pub fn is_strict(&self) -> bool {
        *self == Self::default()
    }

    /// Whether any tolerance can change a value of this column pair. Such a
    /// column is never checked with server-side hashes.
    pub fn touches(&self, kind: Kind, either_fixed_char: bool, is_key: bool) -> bool {
        match kind {
            Kind::Number => self.number_scale.is_some(),
            Kind::Text => {
                self.empty_text_is_null
                    || (self.ignore_char_padding && either_fixed_char)
                    || (self.ignore_key_case && is_key)
            }
            Kind::Timestamp | Kind::Instant { .. } | Kind::Time => self.time_precision.is_some(),
            Kind::BooleanWords | Kind::ZonedInstant => true,
            Kind::Float | Kind::Uuid | Kind::Binary | Kind::Json => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ty(dialect: Dialect, base: &str) -> ColumnType {
        ColumnType::new(dialect, base, Some(16), None, None)
    }

    fn pair(
        s: (Dialect, &str),
        t: (Dialect, &str),
        tolerances: &Tolerances,
    ) -> Result<PairRule, Incomparable> {
        pair_rule((s.0, &ty(s.0, s.1)), (t.0, &ty(t.0, t.1)), None, tolerances)
    }

    #[test]
    fn only_text_long_enough_for_a_uuid_is_compared_with_bytes() {
        let raw = ty(Dialect::Oracle, "raw");
        let with = |length| {
            let text = ColumnType::new(Dialect::MySql, "char", Some(length), None, None);
            pair_rule(
                (Dialect::MySql, &text),
                (Dialect::Oracle, &raw),
                None,
                &Tolerances::default(),
            )
        };
        assert_eq!(with(36).map(|r| r.kind), Ok(Kind::Uuid));
        assert!(with(32).is_err());
    }

    #[test]
    fn rules_do_not_depend_on_direction() {
        let samples = [
            (Dialect::Oracle, "number"),
            (Dialect::Oracle, "date"),
            (Dialect::Oracle, "raw"),
            (Dialect::Oracle, "clob"),
            (Dialect::SqlServer, "bit"),
            (Dialect::SqlServer, "real"),
            (Dialect::SqlServer, "uniqueidentifier"),
            (Dialect::SqlServer, "datetimeoffset"),
            (Dialect::SqlServer, "xml"),
            (Dialect::MySql, "timestamp"),
            (Dialect::MySql, "json"),
            (Dialect::Postgres, "boolean"),
            (Dialect::Postgres, "date"),
            (Dialect::Postgres, "interval"),
            (Dialect::Postgres, "double precision"),
        ];
        let t = Tolerances::default();
        for a in samples {
            for b in samples {
                assert_eq!(pair(a, b, &t), pair(b, a, &t), "{a:?} / {b:?}");
            }
        }
    }

    #[test]
    fn ambiguous_pairs_need_a_decision_from_the_user() {
        let mysql = (Dialect::MySql, "timestamp");
        let pg = (Dialect::Postgres, "timestamp without time zone");
        let mut t = Tolerances::default();
        assert_eq!(pair(mysql, pg, &t), Err(Incomparable::TimeZoneNeeded));
        t.assume_time_zone = Some("UTC".into());
        assert_eq!(pair(mysql, pg, &t).unwrap().kind, Kind::ZonedInstant);

        let flag = (Dialect::Oracle, "char");
        let boolean = (Dialect::Postgres, "boolean");
        assert_eq!(
            pair(flag, boolean, &t),
            Err(Incomparable::BooleanWordsNeeded)
        );
    }

    #[test]
    fn unknown_types_compare_only_within_one_engine() {
        let t = Tolerances::default();
        let interval = (Dialect::Postgres, "interval");
        assert_eq!(
            pair(interval, interval, &t).unwrap().conversions,
            vec![Conversion::ServerText]
        );
        assert_eq!(
            pair((Dialect::Oracle, "interval day to second"), interval, &t),
            Err(Incomparable::Types)
        );
    }

    #[test]
    fn tolerances_reject_misspelled_names() {
        assert!(serde_json::from_str::<Tolerances>(r#"{"ignore_char_paddin":true}"#).is_err());
    }
}
