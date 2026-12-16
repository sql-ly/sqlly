//! Example text for the Change rows inputs, built from the open table's
//! own columns so the hints never name columns the table doesn't have.

use sqlly_core::ResultColumn;

/// `column = literal` examples for the row filter and the set-columns box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationExamples {
    pub predicate: String,
    pub assignment: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarKind {
    Number,
    Text,
    Boolean,
}

impl ScalarKind {
    /// The Arrow type name as `DataType`'s `Display` writes it.
    fn of(data_type: &str) -> Option<Self> {
        let data_type = data_type.trim();
        if ["Utf8", "LargeUtf8", "Utf8View"].contains(&data_type) {
            Some(Self::Text)
        } else if data_type == "Boolean" {
            Some(Self::Boolean)
        } else if ["Int", "UInt", "Float", "Decimal"]
            .iter()
            .any(|prefix| data_type.starts_with(prefix))
        {
            Some(Self::Number)
        } else {
            None
        }
    }

    fn sample(self) -> &'static str {
        match self {
            Self::Number => "42",
            Self::Text => "'…'",
            Self::Boolean => "true",
        }
    }
}

/// Plain identifiers only: a quoted name in a hint would teach a quoting
/// rule the filter dialect may not share.
fn plain_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Examples for `columns`, or `None` when no column is a plain scalar.
/// The filter prefers an id-like column; the assignment prefers a text
/// column other than the one the filter names.
pub fn mutation_examples(columns: &[ResultColumn]) -> Option<MutationExamples> {
    let scalars = columns
        .iter()
        .filter(|column| plain_identifier(&column.name))
        .filter_map(|column| ScalarKind::of(&column.data_type).map(|kind| (column, kind)))
        .collect::<Vec<_>>();
    let is_id = |name: &str| {
        let name = name.to_ascii_lowercase();
        name == "id" || name.ends_with("_id")
    };
    let (key, key_kind) = scalars
        .iter()
        .find(|(column, _)| is_id(&column.name))
        .or_else(|| scalars.first())
        .copied()?;
    let others = scalars
        .iter()
        .filter(|(column, _)| column.name != key.name && !is_id(&column.name))
        .collect::<Vec<_>>();
    let assignment = others
        .iter()
        .find(|(_, kind)| *kind == ScalarKind::Text)
        .or_else(|| others.first())
        .map(|(column, kind)| format!("{} = {}", column.name, kind.sample()));
    Some(MutationExamples {
        predicate: format!("{} = {}", key.name, key_kind.sample()),
        assignment,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
        }
    }

    #[test]
    fn examples_use_the_tables_own_columns() {
        let columns = [
            column("vector", "FixedSizeList(8 x Float32)"),
            column("doc_id", "Utf8"),
            column("chunk_id", "Utf8"),
            column("position", "Int32"),
            column("section", "Utf8"),
        ];
        assert_eq!(
            mutation_examples(&columns),
            Some(MutationExamples {
                predicate: "doc_id = '…'".into(),
                assignment: Some("section = '…'".into()),
            })
        );
    }

    #[test]
    fn numbers_and_odd_names_are_handled() {
        let columns = [
            column("weird name", "Utf8"),
            column("score", "Float64"),
            column("active", "Boolean"),
        ];
        assert_eq!(
            mutation_examples(&columns),
            Some(MutationExamples {
                predicate: "score = 42".into(),
                assignment: Some("active = true".into()),
            })
        );
        assert_eq!(
            mutation_examples(&[column("embedding", "List(Float32)")]),
            None
        );
        let single = mutation_examples(&[column("id", "Int64")]).unwrap();
        assert_eq!(single.predicate, "id = 42");
        assert_eq!(single.assignment, None);
    }
}
