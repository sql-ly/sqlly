//! What DAX IntelliSense knows about the connected model.

use sqlly_lang::sqlmodel::{ModelSnapshot, ObjectBody};

use crate::semantic_model::answer::MEASURE_TYPE;

/// A column or a measure of a table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DaxColumn {
    pub name: String,
    pub data_type: String,
    pub measure: bool,
    /// What it is for, and its formula when the account may read it.
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DaxTable {
    pub name: String,
    pub description: Option<String>,
    pub columns: Vec<DaxColumn>,
}

/// The model's tables with their columns and measures.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DaxSchema {
    pub tables: Vec<DaxTable>,
}

impl DaxSchema {
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    pub fn table(&self, name: &str) -> Option<&DaxTable> {
        self.tables.iter().find(|t| {
            t.name.eq_ignore_ascii_case(name) || t.name.to_lowercase() == name.to_lowercase()
        })
    }

    pub fn measures(&self) -> impl Iterator<Item = (&DaxTable, &DaxColumn)> {
        self.tables
            .iter()
            .flat_map(|t| t.columns.iter().filter(|c| c.measure).map(move |c| (t, c)))
    }

    pub fn measure(&self, name: &str) -> Option<(&DaxTable, &DaxColumn)> {
        let name = name.to_lowercase();
        self.measures().find(|(_, c)| c.name.to_lowercase() == name)
    }

    /// Whether any table has a column or measure of this name.
    pub fn has_name(&self, name: &str) -> bool {
        let name = name.to_lowercase();
        self.tables
            .iter()
            .any(|t| t.columns.iter().any(|c| c.name.to_lowercase() == name))
    }
}

impl DaxTable {
    pub fn column(&self, name: &str) -> Option<&DaxColumn> {
        let name = name.to_lowercase();
        self.columns.iter().find(|c| c.name.to_lowercase() == name)
    }
}

/// The schema in the data model the explorer loads for a semantic model
/// connection (`crate::semantic_model` fills it: measures arrive as columns
/// typed `measure`).
pub fn schema_from_model(snapshot: &ModelSnapshot) -> DaxSchema {
    let mut tables: Vec<DaxTable> = snapshot
        .objects()
        .filter_map(|entry| {
            let ObjectBody::Table(body) = &entry.body else {
                return None;
            };
            Some(DaxTable {
                name: entry.reference.name.spelling().to_string(),
                description: body.descriptions.table.clone(),
                columns: body
                    .columns
                    .iter()
                    .map(|c| {
                        let name = c.name.spelling().to_string();
                        let native = c.ty.as_ref().map_or("", |t| t.native.as_str());
                        DaxColumn {
                            description: body
                                .descriptions
                                .columns
                                .get(&name.to_lowercase())
                                .cloned(),
                            measure: native.eq_ignore_ascii_case(MEASURE_TYPE),
                            data_type: native.to_string(),
                            name,
                        }
                    })
                    .collect(),
            })
        })
        .collect();
    tables.sort_by_key(|t| t.name.to_lowercase());
    tables.dedup_by(|a, b| a.name == b.name);
    DaxSchema { tables }
}
