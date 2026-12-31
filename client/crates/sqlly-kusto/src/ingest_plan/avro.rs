//! The columns of an Avro file, read from the schema in its header. The
//! records themselves are not decoded: the file is sent as it is.
//!
//! <https://avro.apache.org/docs/1.12.0/specification/#object-container-files>

use std::io::Read;

use serde_json::Value;

use super::commands::ColumnSpec;
use super::values::ScalarType;

/// A header larger than this is not a header.
const MAX_HEADER_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug)]
pub enum AvroError {
    Io(std::io::Error),
    /// Not an Avro container file.
    NotAvro,
    /// The top level is not a record, so it has no columns.
    NotARecord,
}

impl From<std::io::Error> for AvroError {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::UnexpectedEof => Self::NotAvro,
            _ => Self::Io(error),
        }
    }
}

/// The columns of the file `input` starts, in file order.
pub fn columns(input: impl Read) -> Result<Vec<ColumnSpec>, AvroError> {
    let mut input = input.take(MAX_HEADER_BYTES);
    let mut magic = [0; 4];
    input.read_exact(&mut magic)?;
    if &magic != b"Obj\x01" {
        return Err(AvroError::NotAvro);
    }
    loop {
        let mut entries = long(&mut input)?;
        if entries == 0 {
            return Err(AvroError::NotAvro);
        }
        if entries < 0 {
            entries = entries.checked_neg().ok_or(AvroError::NotAvro)?;
            long(&mut input)?;
        }
        for _ in 0..entries {
            let key = bytes(&mut input)?;
            let value = bytes(&mut input)?;
            if key == b"avro.schema" {
                let schema = serde_json::from_slice(&value).map_err(|_| AvroError::NotAvro)?;
                return fields(&schema);
            }
        }
    }
}

fn long(input: &mut impl Read) -> Result<i64, AvroError> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let mut byte = [0];
        input.read_exact(&mut byte)?;
        value |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            return Ok((value >> 1) as i64 ^ -((value & 1) as i64));
        }
    }
    Err(AvroError::NotAvro)
}

fn bytes(input: &mut impl Read) -> Result<Vec<u8>, AvroError> {
    let length = u64::try_from(long(input)?).map_err(|_| AvroError::NotAvro)?;
    let mut out = Vec::new();
    // `take` rather than a buffer of the stated length, which may be a lie.
    let read = input.by_ref().take(length).read_to_end(&mut out)?;
    if read as u64 == length {
        Ok(out)
    } else {
        Err(AvroError::NotAvro)
    }
}

fn fields(schema: &Value) -> Result<Vec<ColumnSpec>, AvroError> {
    schema
        .get("fields")
        .and_then(Value::as_array)
        .ok_or(AvroError::NotARecord)?
        .iter()
        .map(|field| {
            let name = field.get("name").and_then(Value::as_str);
            Ok(ColumnSpec {
                name: name.ok_or(AvroError::NotAvro)?.to_string(),
                ty: field.get("type").map_or(ScalarType::Dynamic, column_type),
            })
        })
        .collect()
}

/// Logical types stay the numbers they are stored as unless the documented
/// mapping has a transform for them, which the user picks.
fn column_type(ty: &Value) -> ScalarType {
    match ty {
        Value::String(name) => match name.as_str() {
            "boolean" => ScalarType::Bool,
            "int" => ScalarType::Int,
            "long" => ScalarType::Long,
            "float" | "double" => ScalarType::Real,
            "string" | "enum" => ScalarType::String,
            _ => ScalarType::Dynamic,
        },
        // `["null", T]` is an optional T.
        Value::Array(branches) => {
            let mut some = branches.iter().filter(|b| b.as_str() != Some("null"));
            match (some.next(), some.next()) {
                (Some(only), None) => column_type(only),
                _ => ScalarType::Dynamic,
            }
        }
        Value::Object(map) => map.get("type").map_or(ScalarType::Dynamic, column_type),
        _ => ScalarType::Dynamic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zigzag(n: i64) -> Vec<u8> {
        let mut value = ((n << 1) ^ (n >> 63)) as u64;
        let mut out = Vec::new();
        while value >= 0x80 {
            out.push(value as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    fn file(schema: &str) -> Vec<u8> {
        let mut out = b"Obj\x01".to_vec();
        out.extend(zigzag(2));
        for (key, value) in [("avro.codec", "null"), ("avro.schema", schema)] {
            for text in [key, value] {
                out.extend(zigzag(text.len() as i64));
                out.extend(text.as_bytes());
            }
        }
        out.extend(zigzag(0));
        out
    }

    #[test]
    fn columns_come_from_the_header() {
        let schema = r#"{"type":"record","name":"r","fields":[
            {"name":"id","type":"long"},
            {"name":"who","type":["null","string"]},
            {"name":"at","type":{"type":"long","logicalType":"timestamp-millis"}},
            {"name":"either","type":["int","string"]},
            {"name":"list","type":{"type":"array","items":"int"}}]}"#;
        let columns = columns(&file(schema)[..]).unwrap();
        let types: Vec<_> = columns
            .iter()
            .map(|c| (c.name.as_str(), c.ty.kql()))
            .collect();
        assert_eq!(
            types,
            [
                ("id", "long"),
                ("who", "string"),
                ("at", "long"),
                ("either", "dynamic"),
                ("list", "dynamic")
            ]
        );
    }

    #[test]
    fn broken_files_are_errors_not_panics() {
        let good = file(r#"{"type":"record","fields":[]}"#);
        for cut in 0..good.len() - 1 {
            assert!(matches!(columns(&good[..cut]), Err(AvroError::NotAvro)));
        }
        assert!(matches!(columns(&b"PAR1abcd"[..]), Err(AvroError::NotAvro)));
        assert!(matches!(
            columns(&file("\"long\"")[..]),
            Err(AvroError::NotARecord)
        ));
        let mut huge = b"Obj\x01".to_vec();
        huge.extend(zigzag(1));
        huge.extend(zigzag(i64::MAX));
        assert!(matches!(columns(&huge[..]), Err(AvroError::NotAvro)));
    }
}
