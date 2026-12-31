use std::collections::HashMap;

use super::super::build::{from_metadata, from_olap, from_statistics, from_views, storage};
use super::super::*;
use super::*;

fn set(columns: &str, rows: &[&str]) -> MaterializedResultSet {
    MaterializedResultSet {
        columns: columns
            .split('|')
            .map(|name| ResultColumn {
                name: name.to_string(),
                data_type: "string".into(),
                nullable: true,
            })
            .collect(),
        rows: rows
            .iter()
            .map(|row| row.split('|').map(optional).collect())
            .collect(),
    }
}

/// Column names and enumeration codes as MS-SSAS-T defines them.
fn metadata() -> ModelCatalog {
    let sets = HashMap::from([
        (
            "TABLES",
            set(
                "ID|ModelID|Name|Description|IsHidden|SystemFlags",
                &[
                    "10|1|Sales|Orders, one row per line|false|0",
                    "11|1|Date||false|2",
                    "12|1|DateTableTemplate||true|1",
                ],
            ),
        ),
        (
            "COLUMNS",
            set(
                "ID|TableID|ExplicitName|InferredName|ExplicitDataType|InferredDataType|Type|IsKey|IsHidden|IsNullable|Expression",
                &[
                    "100|10|OrderDate||9|19|1|false|true|true|",
                    "101|10|Amount||1|10|1|false|false|true|",
                    "102|10|Tax||8|19|2|false|false|true|Sales[Amount] * 0.2",
                    "103|10|RowNumber-2662979B|||6|3|false|true|false|",
                    "110|11||Date||9|4|true|false|false|",
                    "120|12|x||2||1|false|false|false|",
                ],
            ),
        ),
        (
            "MEASURES",
            set(
                "ID|TableID|Name|DataType|Expression|Description|FormatString",
                &["200|10|Total Sales|10|SUM ( Sales[Amount] )|Before tax|#,0"],
            ),
        ),
        (
            "RELATIONSHIPS",
            set(
                "ID|Name|IsActive|CrossFilteringBehavior|FromTableID|FromColumnID|FromCardinality|ToTableID|ToColumnID|ToCardinality",
                &["300|r1|true|1|10|100|2|11|110|1"],
            ),
        ),
        (
            "HIERARCHIES",
            set("ID|TableID|Name|IsHidden", &["400|11|Calendar|false"]),
        ),
        (
            "LEVELS",
            set(
                "ID|HierarchyID|Ordinal|Name",
                &["501|400|1|Month", "500|400|0|Year"],
            ),
        ),
        (
            "PARTITIONS",
            set(
                "ID|TableID|Name|QueryDefinition|State|Type|Mode|RefreshedTime",
                &[
                    "600|10|Sales-2026|let Source = 1 in Source|1|4|0|2026-12-01T02:00:00",
                    "601|11|Date|CALENDARAUTO()|1|2|0|",
                ],
            ),
        ),
        (
            "ROLES",
            set("ID|Name|ModelPermission|Description", &["700|North|2|"]),
        ),
    ]);
    from_metadata(&sets)
}

#[test]
fn tabular_metadata_becomes_a_catalog() {
    let model = metadata();
    assert_eq!(
        model.tables.iter().map(|t| &t.name).collect::<Vec<_>>(),
        ["Date", "Sales"],
        "the engine's own tables are left out"
    );
    assert_eq!(model.tables[0].expression, "CALENDARAUTO()");
    let columns: Vec<_> = model
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.data_type.as_str(), c.calculated))
        .collect();
    assert_eq!(
        columns,
        [
            ("Date", "dateTime", false),
            ("Amount", "decimal", false),
            ("OrderDate", "dateTime", false),
            ("Tax", "double", true),
        ]
    );
    let r = &model.relationships[0];
    assert!(r.from_many && !r.to_many && r.active && !r.both_directions);
    assert_eq!(
        (r.from_column.as_str(), r.to_column.as_str()),
        ("OrderDate", "Date")
    );
    assert_eq!(model.hierarchies[0].levels, ["Year", "Month"]);
    assert_eq!(model.partitions[1].kind, "M");
    assert_eq!(model.roles[0].permission, "Read");
}

#[test]
fn info_view_rows_are_read_with_bracketed_headings() {
    let model = from_views(
        &set("[Name]|[IsHidden]", &["Sales|False"]),
        &set(
            "[Name]|[Table]|[DataType]|[Type]|[IsKey]",
            &[
                "Amount|Sales|Decimal|Data|False",
                "RowNumber|Sales|Integer|RowNumber|False",
            ],
        ),
        &set("[Name]|[Table]|[Expression]", &["Total|Sales|"]),
        &set(
            "[FromTable]|[FromColumn]|[FromCardinality]|[ToTable]|[ToColumn]|[ToCardinality]|[IsActive]|[CrossFilteringBehavior]",
            &["Sales|DateKey|Many|Date|DateKey|One|True|BothDirections"],
        ),
    );
    assert_eq!(model.columns.len(), 1);
    assert_eq!(model.columns[0].data_type, "decimal");
    assert!(model.relationships[0].from_many && model.relationships[0].both_directions);
    assert_eq!(model.source, CatalogSource::Views);
}

#[test]
fn olap_rowsets_give_readers_tables_measures_and_hierarchies() {
    let model = from_olap(
        &set(
            "MEASURE_NAME|MEASURE_CAPTION|MEASUREGROUP_NAME|DATA_TYPE|MEASURE_IS_VISIBLE",
            &["Sales Amount|Sales Amount|Internet Sales|6|true"],
        ),
        &set(
            "DIMENSION_UNIQUE_NAME|HIERARCHY_NAME|HIERARCHY_CAPTION|HIERARCHY_UNIQUE_NAME|DIMENSION_TYPE|HIERARCHY_ORIGIN|HIERARCHY_IS_VISIBLE",
            &[
                "[Date]|Calendar|Calendar|[Date].[Calendar]|1|1|true",
                "[Date]|Year|Year|[Date].[Year]|1|2|true",
                "[Measures]|Measures|Measures|[Measures]|2|2|true",
            ],
        ),
        &set(
            "HIERARCHY_UNIQUE_NAME|LEVEL_NAME|LEVEL_NUMBER|LEVEL_TYPE|LEVEL_DBTYPE",
            &[
                "[Date].[Calendar]|(All)|0|1|3",
                "[Date].[Calendar]|Year|1|20|3",
                "[Date].[Calendar]|Month|2|132|3",
                "[Date].[Year]|(All)|0|1|130",
                "[Date].[Year]|Year|1|20|3",
            ],
        ),
    );
    assert_eq!(model.tables.len(), 2, "the measure group gets a table too");
    assert_eq!(model.columns.len(), 1);
    assert_eq!(model.columns[0].data_type, "int64");
    assert_eq!(model.hierarchies[0].levels, ["Year", "Month"]);
    assert_eq!(model.measures[0].data_type, "decimal");
    assert!(!model.notes.is_empty());
}

#[test]
fn column_statistics_are_the_last_resort() {
    let model = from_statistics(&set(
        "[Table Name]|[Column Name]|[Cardinality]",
        &["Sales|Amount|10", "Sales|RowNumber-2662979B|99"],
    ));
    assert_eq!(model.tables.len(), 1);
    assert_eq!(model.columns.len(), 1);
    assert_eq!(model.source, CatalogSource::Statistics);
}

#[test]
fn measures_are_listed_with_their_table_and_formula() {
    let model = metadata();
    let columns = answer(
        &CatalogRequest::Columns {
            table: "sales".into(),
        },
        &model,
    );
    assert_eq!(columns.rows.len(), 4);
    assert_eq!(columns.rows[3][0], text("Total Sales"));
    assert_eq!(columns.rows[3][1], text(MEASURE_TYPE));
    let comments = answer(
        &CatalogRequest::Comments {
            table: Some("Sales".into()),
            search: Some("tax".into()),
        },
        &model,
    );
    assert_eq!(
        comments.rows,
        vec![vec![
            text(MODEL_SCHEMA),
            text("Sales"),
            text("Total Sales"),
            text("Before tax\n= SUM ( Sales[Amount] )"),
        ]]
    );
}

/// Metadata rows are read by position: every answer must be as wide as the
/// columns it declares.
#[test]
fn every_answer_fits_its_columns() {
    let model = metadata();
    let s = || "Model".to_string();
    let queries = [
        MetadataQuery::ServerCapability,
        MetadataQuery::Databases,
        MetadataQuery::Schemas,
        MetadataQuery::SchemaObjectCounts,
        MetadataQuery::Tables { schema: None },
        MetadataQuery::Views { schema: None },
        MetadataQuery::ProgrammableObjects { schema: None },
        MetadataQuery::ObjectInventory { schema: None },
        MetadataQuery::AllColumns,
        MetadataQuery::AllForeignKeys,
        MetadataQuery::AllPrimaryKeys,
        MetadataQuery::Columns {
            schema: s(),
            object: "Sales".into(),
        },
        MetadataQuery::TableGeneral {
            schema: s(),
            table: "Sales".into(),
        },
        MetadataQuery::ColumnGeneral {
            schema: s(),
            table: "Sales".into(),
            column: "Amount".into(),
        },
        MetadataQuery::ObjectGeneral {
            schema: s(),
            object: "Sales".into(),
        },
        MetadataQuery::ObjectDefinition {
            schema: s(),
            object: "Sales".into(),
        },
        MetadataQuery::DatabaseGeneral {
            database: "AW".into(),
        },
        MetadataQuery::Extensions,
    ];
    for query in queries {
        let request = CatalogRequest::parse(&model_sql(&query)).expect("round trip");
        let set = answer(&request, &model);
        assert_eq!(set.columns.len(), shape(&query).len(), "{query:?}");
        for row in &set.rows {
            assert_eq!(row.len(), set.columns.len(), "{query:?}");
        }
    }
    for section in ModelSection::ALL {
        for row in section_table(section, &model).rows {
            assert_eq!(row.len(), section_table(section, &model).columns.len());
        }
    }
}

#[test]
fn hostile_names_stay_inside_the_request() {
    for name in ["o'brien", "a\\'; EVALUATE T; --", "100%27", "日本\n"] {
        let request = CatalogRequest::Columns { table: name.into() };
        let sent = request.to_text();
        assert_eq!(sent.matches('\'').count(), 2, "{sent}");
        assert_eq!(CatalogRequest::parse(&sent), Some(request));
    }
    assert_eq!(CatalogRequest::parse("SELECT 'x'"), None);
    assert_eq!(
        CatalogRequest::parse(&format!("{CATALOG_TAG}{{\"kind\":\"tables\"}}'; ALTER 'x'")),
        None
    );
}

#[test]
fn a_measure_draft_is_a_query_and_nothing_else() {
    assert_eq!(
        measure_draft("Sales", "Total [x]", "SUM ( Sales[Amount] )"),
        "DEFINE\n    MEASURE 'Sales'[Total [x]]] =\n        SUM ( Sales[Amount] )\n\nEVALUATE\nROW(\"Total [x]\", [Total [x]]])\n"
    );
    let queries = sqlly_lang::dax::queries(&definition_draft(&metadata(), "Sales"));
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].language, sqlly_lang::dax::QueryLanguage::Dax);
    // Without the formula there is nothing to change, only to evaluate.
    assert!(measure_draft("Sales", "Total", "").starts_with("EVALUATE"));
}

#[test]
fn storage_adds_up_segments_dictionaries_and_hierarchies() {
    let columns = set(
        "DIMENSION_NAME|TABLE_ID|COLUMN_ID|ATTRIBUTE_NAME|COLUMN_TYPE|COLUMN_ENCODING|DATATYPE|ISROWNUMBER|DICTIONARY_SIZE",
        &[
            "Sales|Sales (10)|Amount (101)|Amount|BASIC_DATA|2|DBTYPE_CY|false|120",
            "Sales|Sales (10)|Customer (102)|Customer|BASIC_DATA|1|DBTYPE_WSTR|false|9000",
            "Sales|Sales (10)|RowNumber (1)|RowNumber|BASIC_DATA|2|DBTYPE_I8|true|120",
            "Sales|H$Sales (10)$Customer (102)|POS|Customer|HIERARCHY_POSITION_TO_DATAID|0||false|0",
        ],
    );
    let segments = set(
        "TABLE_ID|COLUMN_ID|USED_SIZE|RECORDS_COUNT",
        &[
            "Sales (10)|Amount (101)|400|50",
            "Sales (10)|Amount (101)|600|50",
            "Sales (10)|Customer (102)|700|100",
            "H$Sales (10)$Customer (102)|POS|300|40",
        ],
    );
    let distinct = set("Table Name|Column Name|Cardinality", &["Sales|Customer|40"]);
    let found = storage(&columns, &segments, Some(&distinct));
    assert_eq!(
        found.len(),
        2,
        "row numbers and index columns are not listed"
    );
    assert_eq!(found[0].column, "Customer");
    assert_eq!(found[0].total_bytes(), 9000 + 700 + 300);
    assert_eq!(found[0].cardinality, Some(40));
    assert_eq!((found[1].data_bytes, found[1].rows), (1000, 100));
    assert_eq!(found[1].encoding, "Value");
    assert_eq!(storage_from_table(&storage_table(&found)), found);
}
