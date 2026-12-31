use std::collections::HashSet;

use super::*;
use crate::vertipaq::analyze_vertipaq;

/// Trimmed from the shape Bravo 1.0 writes: references, nulls and wrapped
/// lists included.
const MODEL: &str = r#"{"$id":"1","DaxModelVersion":"1.2.0","ExtractorApp":"Bravo","ExtractorAppVersion":"1.0.2","ModelName":"Contoso","ExtractionDate":"2023-03-28T13:41:48.9489073Z",
"Tables":[
 {"$id":"2","Model":{"$ref":"1"},"TableName":"Sales","RowsCount":100,"Measures":[{"$id":"9","MeasureName":"Total"}],
  "Columns":[
   {"$id":"3","Table":{"$ref":"2"},"ColumnName":"RowNumber-1","ColumnCardinality":0,"IsRowNumber":true,"IsReferenced":false,"DictionarySize":136,"ColumnSegments":[{"$id":"5","UsedSize":128}]},
   {"$id":"4","Table":{"$ref":"2"},"ColumnName":"Key","DataType":"Int64","ColumnCardinality":50,"Encoding":"HASH","IsReferenced":null,"DictionarySize":10,
    "GroupByColumns":{"$id":"6","$values":[]},
    "ColumnSegments":[{"$id":"7","UsedSize":30},{"$id":"8","UsedSize":12}],"ColumnHierarchies":[{"UsedSize":7}]}]},
 {"$id":"10","TableName":{"Name":"Product"},"RowsCount":5,"Columns":{"$id":"11","$values":[
   {"$id":"12","ColumnName":{"Name":"Key"},"DataSize":40,"HierarchiesSize":-1,"IsReferenced":false}]}}],
"Relationships":[
 {"$id":"13","FromColumn":{"$ref":"4"},"ToColumn":{"$ref":"12"},"IsActive":true,"UsedSizeFrom":32,"MissingKeys":3,"InvalidRows":4},
 {"$id":"14","FromColumn":{"$ref":"4"},"ToColumn":{"$ref":"999"}}]}"#;

#[test]
fn a_file_with_references_older_names_and_wrapped_lists_is_read() {
    let with_bom = format!("\u{feff}{MODEL}");
    let model = parse_dax_model(with_bom.as_bytes()).unwrap();
    assert_eq!(model.name, "Contoso");
    assert_eq!(model.extractor.as_deref(), Some("Bravo 1.0.2"));
    let sales = &model.tables[0];
    assert_eq!((sales.rows, sales.measures), (Some(100), 1));
    let key = &sales.columns[1];
    assert_eq!(
        (key.data_bytes, key.dictionary_bytes, key.hierarchy_bytes),
        (42, 10, 7)
    );
    let product = &model.tables[1];
    assert_eq!(product.name, "Product");
    assert_eq!(product.columns[0].data_bytes, 40);
    assert_eq!(product.columns[0].hierarchy_bytes, 0, "-1 is not a size");
    assert_eq!(model.relationships.len(), 1, "an end that is not there");
    assert_eq!(model.relationships[0].to_table, "Product");
    assert_eq!(model.relationships[0].missing_keys, 3);
}

#[test]
fn only_a_column_the_file_calls_unused_is_reported_as_unused() {
    let rows = parse_dax_model(MODEL.as_bytes()).unwrap().storage_rows();
    let used: Vec<bool> = rows.iter().map(|r| r.is_referenced).collect();
    assert_eq!(used, [true, true, false]);
}

#[test]
fn what_the_source_does_not_know_is_not_written_as_a_fact() {
    let source = r#"{"Tables":[{"TableName":"A","RowsCount":-1,"Columns":[{"ColumnName":"x"}]}]}"#;
    let model = parse_dax_model(source.as_bytes()).unwrap();
    assert_eq!(model.tables[0].rows, None, "-1 is not an empty table");
    let parts = model.to_parts("1.0", Utc::now()).unwrap();
    assert_eq!(parse_dax_model(&parts[0].1).unwrap().tables[0].rows, None);
    let view = part(&parts, VPA_VIEW_PART);
    assert_eq!(
        view["Columns"][0]["IsReferenced"], true,
        "unknown, not unused"
    );
}

#[test]
fn a_small_file_cannot_ask_for_memory_without_end() {
    assert!(!has_more_values_than(b"[1,2,3]", 3));
    assert!(has_more_values_than(b"[1,2,3]", 2));
    let bomb = format!("{{\"Tables\":[{}0]}}", "0,".repeat(MAX_VALUES));
    assert_eq!(
        parse_dax_model(bomb.as_bytes()),
        Err(VpaxError::TooManyValues)
    );
}

#[test]
fn a_definition_cannot_ask_for_memory_without_end() {
    let bomb = format!("[{}0]", "0,".repeat(MAX_BIM_VALUES)).into_bytes();
    let read = |path: &str| definition_from_files(&[(path.into(), bomb.clone())]);
    assert_eq!(
        read(MODEL_BIM_PART).err(),
        Some(VpaxError::DefinitionTooLarge(MODEL_BIM_PART.into()))
    );
    // TMDL is read as lines, not as a tree.
    assert!(read("tables/T.tmdl").is_ok());
}

#[test]
fn hostile_json_is_refused_not_followed() {
    let deep = format!("{{\"Tables\":{}{}}}", "[".repeat(5_000), "]".repeat(5_000));
    assert!(matches!(
        parse_dax_model(deep.as_bytes()),
        Err(VpaxError::NotJson(_))
    ));
    assert_eq!(parse_dax_model(b"{}"), Err(VpaxError::NotAModel));
    assert!(parse_dax_model(b"PK").is_err());
    // A reference loop is only text: nothing follows it.
    let looped = r#"{"$id":"1","Tables":[{"$ref":"1"}],"Relationships":[{"FromColumn":{"$ref":"1"},"ToColumn":{"$ref":"1"}}]}"#;
    let model = parse_dax_model(looped.as_bytes()).unwrap();
    assert!(model.relationships.is_empty());
}

fn part(parts: &[(String, Vec<u8>)], name: &str) -> Value {
    let bytes = &parts.iter().find(|(n, _)| n == name).unwrap().1;
    assert!(bytes.starts_with(BOM.as_bytes()));
    serde_json::from_str(&text(bytes)).unwrap()
}

#[test]
fn an_export_reads_back_with_the_same_sizes() {
    let model = parse_dax_model(MODEL.as_bytes()).unwrap();
    let parts = model.to_parts("1.0", Utc::now()).unwrap();
    let again = parse_dax_model(&parts[0].1).unwrap();
    assert_eq!(again.relationships, model.relationships);
    let report = |m: &VpaxModel| analyze_vertipaq("m", m.storage_rows());
    assert_eq!(report(&again), report(&model));
    let view = part(&parts, VPA_VIEW_PART);
    assert_eq!(view["Tables"][0]["RowsCount"], 100);
    assert_eq!(view["Columns"][1]["FullColumnName"], "'Sales'[Key]");
    assert_eq!(view["Columns"][1]["Selectivity"], 0.5);
}

/// Every `$id` is the first property of its object and stands before each
/// `$ref` to it, which is what the reference reader needs.
#[test]
fn references_only_point_backwards() {
    let model = parse_dax_model(MODEL.as_bytes()).unwrap();
    let parts = model.to_parts("1.0", Utc::now()).unwrap();
    let json = text(&parts[0].1);
    assert_eq!(
        json.matches("\"$id\":").count(),
        json.matches("{\"$id\":").count()
    );
    let mut seen = HashSet::new();
    for piece in json.split('{').skip(1) {
        let value = |key: &str| {
            piece
                .strip_prefix(&format!("\"{key}\":\""))
                .and_then(|rest| rest.split('"').next())
        };
        if let Some(id) = value("$id") {
            assert!(seen.insert(id), "{id} is given twice");
        }
        if let Some(id) = value("$ref") {
            assert!(seen.contains(id), "{id} is used before it is given");
        }
    }
}

#[test]
fn storage_rows_have_no_row_count_and_say_so() {
    let row = |table: &str, column: &str| VertiPaqColumnInput {
        table_name: table.into(),
        column_name: column.into(),
        data_type: "Int64".into(),
        cardinality: 9,
        data_bytes: 1,
        dictionary_bytes: 2,
        hierarchy_bytes: 0,
        is_referenced: true,
        encoding: None,
    };
    let model = VpaxModel::from_columns("m", &[row("A", "x"), row("B", "y"), row("A", "z")]);
    assert_eq!(model.tables.len(), 2);
    assert_eq!(model.tables[0].columns.len(), 2);
    assert_eq!(model.tables[0].rows, None);
}

#[test]
fn the_model_definition_part_feeds_the_best_practice_check() {
    let bim = "\u{feff}{\"name\":\"M\",\"model\":{\"tables\":[{\"name\":\"T\",\"columns\":[{\"name\":\"c\",\"dataType\":\"double\"}]}]}}";
    let def = definition_from_files(&[(MODEL_BIM_PART.into(), bim.as_bytes().to_vec())]).unwrap();
    let graph = crate::tmdl_explorer::parse_semantic_model(&def);
    assert_eq!(graph.tables.len(), 1);
    assert_eq!(crate::bpa::run_bpa(&graph).tables_checked, 1);
}
