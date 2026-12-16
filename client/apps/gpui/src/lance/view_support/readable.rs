//! Evidence values as plain "Field: value" lines instead of JSON. The raw
//! JSON stays one click away behind the "Raw details" disclosure.

use serde_json::Value;

/// How many items of a list are shown before "and n more".
const LIST_ITEMS: usize = 8;

/// Keys that only matter to the file format, never to a reader.
const HIDDEN_KEYS: &[&str] = &["schema_version"];

/// Evidence keys with a catalog label; any other key is shown with its
/// underscores turned into spaces.
fn field_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "top_k" => "lance.detective.field_top_k",
        "original_top_k" => "lance.detective.field_original_top_k",
        "record_id" => "lance.detective.field_record_id",
        "exists" => "lance.detective.field_exists",
        "execution" => "lance.detective.field_execution",
        "rank" => "lance.detective.field_rank",
        "target_rank" => "lance.detective.field_target_rank",
        "original_rank" => "lance.detective.field_original_rank",
        "exact_rank" => "lance.detective.field_exact_rank",
        "matches" => "lance.detective.field_matches",
        "match_count" => "lance.detective.field_match_count",
        "dataset_version" => "lance.detective.field_dataset_version",
        "dimensions" => "lance.detective.field_dimensions",
        "expected_dimensions" => "lance.detective.field_expected_dimensions",
        "actual_dimensions" => "lance.detective.field_actual_dimensions",
        "index_present" => "lance.detective.field_index_present",
        "indexed_rows" => "lance.detective.field_indexed_rows",
        "unindexed_rows" => "lance.detective.field_unindexed_rows",
        "counterfactual_query_indices" => "lance.detective.field_counterfactual_query_indices",
        "filters" => "lance.detective.field_filters",
        "distance" => "lance.detective.field_distance",
        "count" => "lance.detective.field_count",
        "mode" => "lance.detective.field_mode",
        "vector_field" => "lance.detective.field_vector_field",
        "metric" => "lance.detective.field_metric",
        "input" => "lance.detective.field_input",
        "dataset" => "lance.detective.field_dataset",
        "model" => "lance.detective.field_model",
        "fts_fields" => "lance.detective.field_fts_fields",
        "reranker" => "lance.detective.field_reranker",
        "target_present" => "lance.detective.field_target_present",
        "target_present_in_original" => "lance.detective.field_target_present_in_original",
        "target_lookup_succeeded" => "lance.detective.field_target_lookup_succeeded",
        "target_exact_rank" => "lance.detective.field_target_exact_rank",
        "exact_rows_examined" => "lance.detective.field_exact_rows_examined",
        "ann_rank" => "lance.detective.field_ann_rank",
        "ranks" => "lance.detective.field_ranks",
        "rank_without_reranker" => "lance.detective.field_rank_without_reranker",
        "counterfactual_cutoff_distance" => "lance.detective.field_cutoff_distance",
        "returned_ids" => "lance.detective.field_returned_ids",
        "record_ids" => "lance.detective.field_record_ids",
        "exact_top_k_ids" => "lance.detective.field_exact_top_k_ids",
        "ann_ids" => "lance.detective.field_ann_ids",
        "index_type" => "lance.detective.field_index_type",
        "expression" => "lance.detective.field_expression",
        "outcome" => "lance.detective.field_outcome",
        "stage" => "lance.detective.field_stage",
        "model_id" => "lance.detective.field_model_id",
        "provider" => "lance.detective.field_provider",
        "provider_model_id" => "lance.detective.field_provider_model_id",
        "revision" => "lance.detective.field_revision",
        "location" => "lance.detective.field_location",
        "external_calls" => "lance.detective.field_external_calls",
        "embedding_nanos" => "lance.detective.field_embedding_nanos",
        "duplicate_rows_ahead_of_target" => "lance.detective.field_duplicates_ahead",
        "observed_hit_count" => "lance.detective.field_observed_hit_count",
        _ => return None,
    })
}

fn field_label(key: &str) -> String {
    match field_key(key) {
        Some(catalog_key) => crate::localization::text(catalog_key).to_string(),
        None => humanize(key),
    }
}

/// `exact_rows_examined` → `Exact rows examined`.
pub(crate) fn humanize(key: &str) -> String {
    let spaced = key.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::Null => crate::localization::text("lance.detective.value_none").to_string(),
        Value::Bool(true) => crate::localization::text("lance.detective.value_yes").to_string(),
        Value::Bool(false) => crate::localization::text("lance.detective.value_no").to_string(),
        Value::String(text) => text.clone(),
        Value::Number(number) => number_text(number),
        Value::Array(items) => list_text(items),
        Value::Object(map) => fields_text(map.len()),
    }
}

/// Whole numbers keep their plain digits (ranks, versions, row counts read
/// as ids here); a fraction is rounded to the score precision in the
/// active language's decimal format instead of showing raw float noise.
fn number_text(number: &serde_json::Number) -> String {
    if number.is_i64() || number.is_u64() {
        return number.to_string();
    }
    match number.as_f64() {
        Some(value) => crate::localization::decimal(value, super::units::SCORE_DECIMALS),
        None => number.to_string(),
    }
}

/// "{count} fields", or "1 field".
fn fields_text(count: usize) -> String {
    if count == 1 {
        return crate::localization::text("lance.detective.value_fields_one").to_string();
    }
    crate::localization::format(
        "lance.detective.value_fields",
        &[("count", &crate::localization::count(count))],
    )
}

/// "{count} entries", or "1 entry".
fn items_text(count: usize) -> String {
    if count == 1 {
        return crate::localization::text("lance.detective.value_items_one").to_string();
    }
    crate::localization::format(
        "lance.detective.value_items",
        &[("count", &crate::localization::count(count))],
    )
}

/// A list on one line: scalars joined by commas, the first `LIST_ITEMS`
/// of a long list and how many more, or a count for a list of records.
fn list_text(items: &[Value]) -> String {
    if items.is_empty() {
        return crate::localization::text("lance.detective.value_empty_list").to_string();
    }
    if items.iter().any(|item| item.is_object() || item.is_array()) {
        return items_text(items.len());
    }
    let shown = items
        .iter()
        .take(LIST_ITEMS)
        .map(scalar_text)
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() <= LIST_ITEMS {
        return shown;
    }
    crate::localization::format(
        "lance.detective.value_list_more",
        &[
            ("items", &shown),
            ("count", &(items.len() - LIST_ITEMS).to_string()),
        ],
    )
}

/// Leaf lines of `value`: those whose every field has a catalog label go
/// to `plain`, the rest (internal names shown humanized) to `technical`.
fn push_lines(
    prefix: &str,
    known: bool,
    value: &Value,
    plain: &mut Vec<String>,
    technical: &mut Vec<String>,
) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, child) in map {
                if HIDDEN_KEYS.contains(&key.as_str()) {
                    continue;
                }
                let label = field_label(key);
                let path = if prefix.is_empty() {
                    label
                } else {
                    format!("{prefix} › {label}")
                };
                let known = known && field_key(key).is_some();
                push_lines(&path, known, child, plain, technical);
            }
        }
        _ => {
            let line = if prefix.is_empty() {
                scalar_text(value)
            } else {
                format!("{prefix}: {}", scalar_text(value))
            };
            if known {
                plain.push(line);
            } else {
                technical.push(line);
            }
        }
    }
}

/// One "Field: value" line per leaf of `value`; nested fields are joined
/// with "›", lists stay on one line.
pub(crate) fn readable_lines(value: &Value) -> String {
    let (mut plain, technical) = readable_split(value);
    plain.extend(technical);
    plain.join("\n")
}

/// [`readable_lines`] split in two: the lines whose fields all have a
/// catalog label, and the lines that name an internal field, which the
/// Detective keeps behind "Raw details" so the pane reads as prose.
pub(crate) fn readable_split(value: &Value) -> (Vec<String>, Vec<String>) {
    let (mut plain, mut technical) = (Vec::new(), Vec::new());
    push_lines("", true, value, &mut plain, &mut technical);
    (plain, technical)
}

/// [`readable_split`] for a map of named values (evidence scope).
pub(crate) fn readable_map_split(
    map: &std::collections::BTreeMap<String, Value>,
) -> (Vec<String>, Vec<String>) {
    readable_split(&Value::Object(
        map.iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    ))
}

/// [`readable_lines`] on one line, for evidence shown inside a sentence.
pub(crate) fn readable_inline(value: &Value) -> String {
    readable_lines(value).replace('\n', "; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_evidence_reads_as_field_value_lines() {
        let text = readable_lines(&json!({
            "schema_version": 1,
            "exact_rows_examined": 15,
            "target_present": true,
            "ranks": {"ann_rank": null},
        }));
        let none = crate::localization::text("lance.detective.value_none");
        let yes = crate::localization::text("lance.detective.value_yes");
        let label = |key: &str| crate::localization::text(key);
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        lines.sort_unstable();
        let mut expected = vec![
            format!("{}: 15", label("lance.detective.field_exact_rows_examined")),
            format!(
                "{} › {}: {none}",
                label("lance.detective.field_ranks"),
                label("lance.detective.field_ann_rank")
            ),
            format!("{}: {yes}", label("lance.detective.field_target_present")),
        ];
        expected.sort_unstable();
        assert_eq!(lines, expected);
        assert!(!text.contains('{') && !text.contains('"'));
        assert!(
            !text.contains("schema_version"),
            "file-format fields are hidden"
        );
    }

    #[test]
    fn query_vector_source_fields_use_catalog_labels() {
        let (plain, technical) = readable_split(&json!({
            "provider_model_id": "all-minilm",
            "revision": "1b226e2802db",
            "location": "local",
            "external_calls": 0,
            "embedding_nanos": 296938167,
        }));
        assert!(technical.is_empty(), "{technical:?}");
        assert_eq!(plain.len(), 5);
    }

    #[test]
    fn known_fields_use_catalog_labels_and_long_lists_are_cut() {
        let text =
            readable_lines(&json!({"top_k": 10, "returned_ids": (1..=12).collect::<Vec<_>>()}));
        let top_k = crate::localization::text("lance.detective.field_top_k");
        assert!(text.contains(&format!("{top_k}: 10")), "{text}");
        assert!(text.contains("1, 2, 3, 4, 5, 6, 7, 8"), "{text}");
        assert!(!text.contains("9, 10"), "{text}");
        assert!(text.contains('4'), "{text}");
    }

    #[test]
    fn one_record_or_field_reads_singular() {
        let one = readable_inline(&json!([{"filter_index": 0}]));
        assert_eq!(
            one,
            crate::localization::text("lance.detective.value_items_one")
        );
        let two = readable_inline(&json!([{"a": 1}, {"b": 2}]));
        assert_eq!(
            two,
            crate::localization::format("lance.detective.value_items", &[("count", "2")])
        );
    }

    #[test]
    fn a_fraction_is_rounded_and_a_whole_number_keeps_its_digits() {
        let text = readable_lines(
            &json!({"cutoff": 0.0003999992331955582, "distance": 0.0, "rows": 1024}),
        );
        assert!(
            text.contains(&format!(
                "Cutoff: {}",
                crate::localization::decimal(0.0004, 4)
            )),
            "{text}"
        );
        assert!(!text.contains("0.000399999"), "{text}");
        assert!(text.contains("Rows: 1024"), "{text}");
    }

    #[test]
    fn internal_fields_split_from_labelled_ones() {
        let (plain, technical) = readable_split(&json!({
            "rank": 1,
            "rank_is_lower_bound_when_null": false,
            "ranks": {"ann_rank": 3, "row_bound": 9},
        }));
        let rank = crate::localization::text("lance.detective.field_rank");
        assert!(plain.contains(&format!("{rank}: 1")), "{plain:?}");
        assert_eq!(plain.len(), 2, "{plain:?}");
        assert_eq!(technical.len(), 2, "{technical:?}");
        assert!(
            technical
                .iter()
                .any(|line| line.starts_with("Rank is lower bound when null")),
            "{technical:?}"
        );
    }

    #[test]
    fn a_bare_value_is_its_text() {
        assert_eq!(readable_lines(&json!(42)), "42");
        assert_eq!(humanize("index_type"), "Index type");
    }
}
