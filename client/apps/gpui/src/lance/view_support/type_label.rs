//! Arrow data types in words: "Text (Utf8)" instead of a bare "Utf8", so a
//! reader who does not know Arrow still sees what a column holds, and one
//! who does still sees the exact type.

/// The kind of value an Arrow type holds, named in the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeKind {
    Text,
    WholeNumber,
    DecimalNumber,
    Boolean,
    Date,
    DateTime,
    Time,
    Duration,
    Binary,
    Vector,
    List,
    Struct,
    Map,
    Categories,
}

/// The kind of the outermost type in `raw` (`Utf8`, `Int64`,
/// `FixedSizeList(8, Float32)`, `List<Utf8>` …), or `None` for a type this
/// does not recognise (shown raw).
fn type_kind(raw: &str) -> Option<TypeKind> {
    let raw = raw.trim();
    let head: String = raw
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    let kind = match head.as_str() {
        "Utf8" | "LargeUtf8" | "Utf8View" | "String" | "LargeString" | "StringView" => {
            TypeKind::Text
        }
        "Int8" | "Int16" | "Int32" | "Int64" | "UInt8" | "UInt16" | "UInt32" | "UInt64" => {
            TypeKind::WholeNumber
        }
        "Float16" | "Float32" | "Float64" | "Decimal32" | "Decimal64" | "Decimal128"
        | "Decimal256" => TypeKind::DecimalNumber,
        "Boolean" | "Bool" => TypeKind::Boolean,
        "Date32" | "Date64" => TypeKind::Date,
        "Timestamp" => TypeKind::DateTime,
        "Time32" | "Time64" => TypeKind::Time,
        "Duration" | "Interval" => TypeKind::Duration,
        "Binary" | "LargeBinary" | "BinaryView" | "FixedSizeBinary" => TypeKind::Binary,
        // A fixed-size list of floats is how Lance stores an embedding.
        "FixedSizeList" if raw.contains("Float") => TypeKind::Vector,
        "FixedSizeList" | "List" | "LargeList" | "ListView" | "LargeListView" => TypeKind::List,
        "Struct" => TypeKind::Struct,
        "Map" => TypeKind::Map,
        "Dictionary" => TypeKind::Categories,
        _ => return None,
    };
    Some(kind)
}

/// `raw` with a plain-language kind in front: "Text (Utf8)", "Whole number
/// (Int64)", "Vector (FixedSizeList(8, Float32))". Unrecognised types are
/// returned unchanged.
pub(in crate::lance) fn arrow_type_label(raw: &str) -> String {
    let Some(kind) = type_kind(raw) else {
        return raw.to_string();
    };
    let key = match kind {
        TypeKind::Text => "lance.type_label.text",
        TypeKind::WholeNumber => "lance.type_label.whole_number",
        TypeKind::DecimalNumber => "lance.type_label.decimal_number",
        TypeKind::Boolean => "lance.type_label.boolean",
        TypeKind::Date => "lance.type_label.date",
        TypeKind::DateTime => "lance.type_label.date_time",
        TypeKind::Time => "lance.type_label.time",
        TypeKind::Duration => "lance.type_label.duration",
        TypeKind::Binary => "lance.type_label.binary",
        TypeKind::Vector => "lance.type_label.vector",
        TypeKind::List => "lance.type_label.list",
        TypeKind::Struct => "lance.type_label.structure",
        TypeKind::Map => "lance.type_label.map",
        TypeKind::Categories => "lance.type_label.categories",
    };
    crate::localization::format(key, &[("arrow_type", raw.trim())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_arrow_types_read_in_words_and_keep_the_exact_type() {
        assert_eq!(arrow_type_label("Utf8"), "Text (Utf8)");
        assert_eq!(arrow_type_label("Int64"), "Whole number (Int64)");
        assert_eq!(arrow_type_label("Float32"), "Decimal number (Float32)");
        assert_eq!(arrow_type_label("Boolean"), "True or false (Boolean)");
        assert_eq!(
            arrow_type_label("FixedSizeList(8, Float32)"),
            "Vector (FixedSizeList(8, Float32))"
        );
        assert_eq!(arrow_type_label("List<Utf8>"), "List (List<Utf8>)");
        assert_eq!(
            arrow_type_label("Timestamp(Microsecond, None)"),
            "Date and time (Timestamp(Microsecond, None))"
        );
    }

    #[test]
    fn unknown_types_are_shown_as_they_are() {
        assert_eq!(arrow_type_label("RunEndEncoded"), "RunEndEncoded");
        assert_eq!(arrow_type_label(""), "");
    }
}
