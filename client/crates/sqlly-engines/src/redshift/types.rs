//! Redshift column types and the cells their text values become.
//!
//! Everything arrives as text. Booleans, integers that fit `i64` and finite
//! floats become typed cells; every other value keeps the server's exact
//! characters, so a `NUMERIC(38, …)`, a timestamp or a number inside a SUPER
//! document is never rounded.

use sqlly_core::CellValue;

/// How a column's text converts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    Bool,
    Integer,
    Real,
    Double,
    Text,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnType {
    /// The type as Redshift SQL spells it, with its length or precision.
    pub name: String,
    pub kind: CellKind,
}

/// The declared type of a result column. `modifier` is -1 when there is
/// none. An unknown type keeps its number, so it can be looked up.
pub fn column_type(oid: u32, modifier: i32) -> ColumnType {
    let (name, kind) = match oid {
        16 => ("boolean".to_string(), CellKind::Bool),
        20 => ("bigint".to_string(), CellKind::Integer),
        21 => ("smallint".to_string(), CellKind::Integer),
        23 => ("integer".to_string(), CellKind::Integer),
        26 => ("oid".to_string(), CellKind::Integer),
        700 => ("real".to_string(), CellKind::Real),
        701 => ("double precision".to_string(), CellKind::Double),
        _ => (text_type_name(oid, modifier), CellKind::Text),
    };
    ColumnType { name, kind }
}

fn text_type_name(oid: u32, modifier: i32) -> String {
    let name = match oid {
        1700 => return numeric_name(modifier),
        1042 => return with_length("char", modifier),
        1043 => return with_length("varchar", modifier),
        18 => "\"char\"",
        19 => "name",
        22 => "int2vector",
        25 => "text",
        30 => "oidvector",
        702 => "abstime",
        705 => "unknown",
        1033 => "aclitem",
        1082 => "date",
        1083 => "time",
        1114 => "timestamp",
        1184 => "timestamptz",
        1186 => "interval",
        1188 => "interval year to month",
        1190 => "interval day to second",
        1266 => "timetz",
        2275 => "cstring",
        2278 => "void",
        3000 => "geometry",
        3001 => "geography",
        3998 => "hllsketch",
        3999 => "geometryhex",
        4000 => "super",
        6551 => "varbyte",
        other => return format!("oid {other}"),
    };
    name.to_string()
}

/// The modifier counts the four bytes of the length header.
fn with_length(name: &str, modifier: i32) -> String {
    match modifier.checked_sub(4) {
        Some(length) if length > 0 => format!("{name}({length})"),
        _ => name.to_string(),
    }
}

fn numeric_name(modifier: i32) -> String {
    let Some(packed) = modifier.checked_sub(4).filter(|packed| *packed >= 0) else {
        return "numeric".to_string();
    };
    let (precision, scale) = ((packed >> 16) & 0xffff, packed & 0xffff);
    // External tables are reported to carry modifiers that do not decode to
    // a possible declaration; a bare name is better than a wrong one.
    if (1..=38).contains(&precision) && scale <= precision {
        format!("numeric({precision},{scale})")
    } else {
        "numeric".to_string()
    }
}

/// One text value as a cell. Text that does not parse as its declared type
/// (`NaN`, `Infinity`, anything unexpected) is kept as it came.
pub fn cell(text: &str, kind: CellKind) -> CellValue {
    let typed = match kind {
        CellKind::Bool => match text {
            "t" | "true" => Some(CellValue::Bool(true)),
            "f" | "false" => Some(CellValue::Bool(false)),
            _ => None,
        },
        CellKind::Integer => text.parse::<i64>().ok().map(CellValue::I64),
        // A REAL goes through `f32` so it shows the digits it was stored
        // with, not the tail its widening to `f64` would add.
        CellKind::Real => text
            .parse::<f32>()
            .ok()
            .and_then(|value| value.to_string().parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .map(CellValue::F64),
        CellKind::Double => text
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .map(CellValue::F64),
        CellKind::Text => None,
    };
    typed.unwrap_or_else(|| CellValue::String(text.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_names_carry_length_and_precision() {
        let name = |oid, modifier| column_type(oid, modifier).name;
        assert_eq!(name(1043, 24), "varchar(20)");
        assert_eq!(name(1042, 5), "char(1)");
        assert_eq!(name(1043, -1), "varchar");
        assert_eq!(name(1700, (10 << 16 | 2) + 4), "numeric(10,2)");
        assert_eq!(name(1700, (38 << 16 | 37) + 4), "numeric(38,37)");
        assert_eq!(name(1700, -1), "numeric");
        assert_eq!(name(1700, (99 << 16 | 2) + 4), "numeric");
        assert_eq!(name(3998, -1), "hllsketch");
        assert_eq!(name(4000, -1), "super");
        assert_eq!(name(123_456, -1), "oid 123456");
        assert_eq!(name(1043, i32::MIN), "varchar");
    }

    #[test]
    fn exact_values_stay_text() {
        let text = |oid, value: &str| cell(value, column_type(oid, -1).kind);
        for (oid, value) in [
            (1700, "12345678901234567890123456789012345.678"),
            (1114, "2026-01-02 03:04:05.123456"),
            (1184, "2026-01-02 03:04:05.1+00"),
            (1083, "24:00:00"),
            (4000, r#"{"n":12345678901234567890.5}"#),
            (6551, "c3a9"),
            (20, "99999999999999999999"),
            (701, "NaN"),
            (701, "-Infinity"),
            (16, "unknown"),
            (999_999, "anything"),
        ] {
            assert_eq!(text(oid, value), CellValue::String(value.into()), "{oid}");
        }
    }

    #[test]
    fn simple_values_are_typed() {
        assert_eq!(cell("t", CellKind::Bool), CellValue::Bool(true));
        assert_eq!(
            cell("-9223372036854775808", CellKind::Integer),
            CellValue::I64(i64::MIN)
        );
        assert_eq!(cell("0.100000001", CellKind::Real), CellValue::F64(0.1));
        assert_eq!(
            cell("0.10000000000000001", CellKind::Double),
            CellValue::F64(0.1)
        );
    }
}
