//! Pure state for the index and table maintenance panel: the selected
//! action, which columns each index type accepts, the catalog intent it
//! produces, and the approval every commit still has to pass. Nothing here
//! touches GPUI or the dataset.

use sqlly_lance::IndexMetadata;
use sqlly_lance::ddl::{CatalogIntent, IndexBuildSpec};

use crate::lance::index_lab::index_lab_model::RehearsalForm;
use crate::lance::lab_backend::LabSchema;

use super::capability_model::MaintenanceSupport;

pub const MAX_INDEX_NAME_LENGTH: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceAction {
    CreateIndex,
    DropIndex,
    OptimizeIndices,
    CompactTable,
}

impl MaintenanceAction {
    pub const ALL: [Self; 4] = [
        Self::CreateIndex,
        Self::DropIndex,
        Self::OptimizeIndices,
        Self::CompactTable,
    ];

    /// The actions this connection can run locally, in menu order. Refresh
    /// and compaction disappear when the server manages them.
    pub fn available(support: &MaintenanceSupport) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|action| match action {
                Self::CreateIndex | Self::DropIndex => true,
                Self::OptimizeIndices => support.index_maintenance.offers_local_action(),
                Self::CompactTable => support.table_maintenance_is_local(),
            })
            .collect()
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::CreateIndex => "lance.maintenance.action_create_index",
            Self::DropIndex => "lance.maintenance.action_drop_index",
            Self::OptimizeIndices => "lance.maintenance.action_optimize_indices",
            Self::CompactTable => "lance.maintenance.action_compact_table",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexTypeDraft {
    IvfFlat,
    BTree,
    Bitmap,
    FullText,
}

impl IndexTypeDraft {
    pub const ALL: [Self; 4] = [Self::IvfFlat, Self::BTree, Self::Bitmap, Self::FullText];

    pub fn index(self) -> usize {
        match self {
            Self::IvfFlat => 0,
            Self::BTree => 1,
            Self::Bitmap => 2,
            Self::FullText => 3,
        }
    }

    pub fn at(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::IvfFlat => "lance.maintenance.type_ivf_flat",
            Self::BTree => "lance.maintenance.type_btree",
            Self::Bitmap => "lance.maintenance.type_bitmap",
            Self::FullText => "lance.maintenance.type_full_text",
        }
    }

    pub fn help_key(self) -> &'static str {
        match self {
            Self::IvfFlat => "lance.maintenance.type_help_ivf_flat",
            Self::BTree => "lance.maintenance.type_help_btree",
            Self::Bitmap => "lance.maintenance.type_help_bitmap",
            Self::FullText => "lance.maintenance.type_help_full_text",
        }
    }

    /// IVF_FLAT indexes a fixed-size vector column; the scalar index types
    /// take any other top-level column.
    pub fn column_candidates(self, schema: &LabSchema) -> Vec<&str> {
        match self {
            Self::IvfFlat => schema
                .vector_columns
                .iter()
                .map(|column| column.path.as_str())
                .collect(),
            Self::BTree | Self::Bitmap | Self::FullText => {
                schema.scalar_columns.iter().map(String::as_str).collect()
            }
        }
    }

    pub fn takes_partitions(self) -> bool {
        matches!(self, Self::IvfFlat)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MaintenanceForm {
    pub action: MaintenanceAction,
    pub index_type: IndexTypeDraft,
    pub column: Option<String>,
    pub metric: sqlly_lance::DistanceMetric,
    pub num_partitions: String,
    pub index_name: String,
    pub existing_index: Option<String>,
    /// `None` refreshes every index.
    pub optimize_index: Option<String>,
    pub retrain: bool,
}

impl Default for MaintenanceForm {
    fn default() -> Self {
        Self {
            action: MaintenanceAction::CreateIndex,
            index_type: IndexTypeDraft::IvfFlat,
            column: None,
            metric: sqlly_lance::DistanceMetric::L2,
            num_partitions: "16".into(),
            index_name: String::new(),
            existing_index: None,
            optimize_index: None,
            retrain: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceValidation {
    ReadOnly,
    HistoricalCheckout,
    ColumnRequired,
    NoCandidateColumn,
    Partitions,
    IndexName,
    IndexRequired,
    NoIndexes,
    CatalogNeedsLanceDb,
    ActionUnavailable,
}

impl MaintenanceValidation {
    pub fn key(self) -> &'static str {
        match self {
            Self::ReadOnly => "lance.maintenance.validation_read_only",
            Self::HistoricalCheckout => "lance.maintenance.validation_historical_checkout",
            Self::ColumnRequired => "lance.maintenance.validation_column_required",
            Self::NoCandidateColumn => "lance.maintenance.validation_no_candidate_column",
            Self::Partitions => "lance.maintenance.validation_partitions",
            Self::IndexName => "lance.maintenance.validation_index_name",
            Self::IndexRequired => "lance.maintenance.validation_index_required",
            Self::NoIndexes => "lance.maintenance.validation_no_indexes",
            Self::CatalogNeedsLanceDb => "lance.maintenance.validation_catalog_needs_lancedb",
            Self::ActionUnavailable => "lance.maintenance.validation_action_unavailable",
        }
    }
}

impl MaintenanceForm {
    /// Keeps the selected column when the index type still accepts it and
    /// otherwise falls back to the first column that type can index.
    pub fn set_schema(&mut self, schema: &LabSchema) {
        let candidates = self.index_type.column_candidates(schema);
        if !self
            .column
            .as_ref()
            .is_some_and(|selected| candidates.contains(&selected.as_str()))
        {
            self.column = candidates.first().map(|column| (*column).to_owned());
        }
    }

    pub fn set_index_type(&mut self, index_type: IndexTypeDraft, schema: Option<&LabSchema>) {
        self.index_type = index_type;
        if let Some(schema) = schema {
            self.set_schema(schema);
        } else {
            self.column = None;
        }
    }

    pub fn column_candidates<'a>(&self, schema: &'a LabSchema) -> Vec<&'a str> {
        self.index_type.column_candidates(schema)
    }

    pub fn index_names(indexes: &[IndexMetadata]) -> Vec<String> {
        indexes.iter().map(|index| index.name.clone()).collect()
    }

    pub fn set_indexes(&mut self, indexes: &[IndexMetadata]) {
        let names = Self::index_names(indexes);
        if !self
            .existing_index
            .as_ref()
            .is_some_and(|selected| names.contains(selected))
        {
            self.existing_index = names.first().cloned();
        }
        if self
            .optimize_index
            .as_ref()
            .is_some_and(|selected| !names.contains(selected))
        {
            self.optimize_index = None;
        }
    }

    /// Keeps the selected action when the connection still offers it.
    pub fn set_support(&mut self, support: &MaintenanceSupport) {
        let available = MaintenanceAction::available(support);
        if !available.contains(&self.action) {
            self.action = available
                .first()
                .copied()
                .unwrap_or(MaintenanceAction::CreateIndex);
        }
    }

    /// The optimize scope menu: "all indices" first, then each index.
    pub fn optimize_scope_index(&self, names: &[String]) -> usize {
        self.optimize_index
            .as_ref()
            .and_then(|selected| names.iter().position(|name| name == selected))
            .map_or(0, |position| position + 1)
    }

    pub fn select_optimize_scope(&mut self, index: usize, names: &[String]) {
        self.optimize_index = index
            .checked_sub(1)
            .and_then(|position| names.get(position).cloned());
    }

    /// The intent behind the selected action, or why it cannot be previewed.
    pub fn intent(
        &self,
        table: &str,
        schema: Option<&LabSchema>,
        context: IntentContext<'_>,
    ) -> Result<CatalogIntent, MaintenanceValidation> {
        if context.historical {
            return Err(MaintenanceValidation::HistoricalCheckout);
        }
        if !context.writable {
            return Err(MaintenanceValidation::ReadOnly);
        }
        if !context.support.catalog_actions {
            return Err(MaintenanceValidation::CatalogNeedsLanceDb);
        }
        if !MaintenanceAction::available(context.support).contains(&self.action) {
            return Err(MaintenanceValidation::ActionUnavailable);
        }
        match self.action {
            MaintenanceAction::CreateIndex => {
                if let Some(schema) = schema
                    && self.index_type.column_candidates(schema).is_empty()
                {
                    return Err(MaintenanceValidation::NoCandidateColumn);
                }
                let Some(column) = self.column.clone() else {
                    return Err(MaintenanceValidation::ColumnRequired);
                };
                let name = self.index_name.trim();
                if !index_name_is_valid(name) {
                    return Err(MaintenanceValidation::IndexName);
                }
                let name = (!name.is_empty()).then(|| name.to_owned());
                let spec = self.index_spec()?;
                Ok(CatalogIntent::CreateIndex {
                    table: table.to_owned(),
                    column,
                    name,
                    spec,
                })
            }
            MaintenanceAction::DropIndex => {
                let Some(index_name) = self.existing_index.clone() else {
                    return Err(MaintenanceValidation::IndexRequired);
                };
                Ok(CatalogIntent::DropIndex {
                    table: table.to_owned(),
                    index_name,
                })
            }
            MaintenanceAction::OptimizeIndices => {
                if context.index_count == 0 {
                    return Err(MaintenanceValidation::NoIndexes);
                }
                Ok(CatalogIntent::OptimizeIndices {
                    table: table.to_owned(),
                    index_names: self.optimize_index.iter().cloned().collect(),
                    retrain: self.retrain,
                })
            }
            MaintenanceAction::CompactTable => Ok(CatalogIntent::CompactTable {
                table: table.to_owned(),
            }),
        }
    }

    /// The create-index request a build estimate times, or why it cannot.
    pub fn estimate_target(
        &self,
        schema: Option<&LabSchema>,
    ) -> Result<(String, IndexBuildSpec), MaintenanceValidation> {
        if let Some(schema) = schema
            && self.index_type.column_candidates(schema).is_empty()
        {
            return Err(MaintenanceValidation::NoCandidateColumn);
        }
        let column = self
            .column
            .clone()
            .ok_or(MaintenanceValidation::ColumnRequired)?;
        Ok((column, self.index_spec()?))
    }

    fn index_spec(&self) -> Result<IndexBuildSpec, MaintenanceValidation> {
        Ok(match self.index_type {
            IndexTypeDraft::IvfFlat => {
                let num_partitions = self
                    .num_partitions
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|partitions| (1..=RehearsalForm::MAX_PARTITIONS).contains(partitions))
                    .ok_or(MaintenanceValidation::Partitions)?;
                IndexBuildSpec::IvfFlat {
                    num_partitions,
                    metric: self.metric,
                }
            }
            IndexTypeDraft::BTree => IndexBuildSpec::BTree,
            IndexTypeDraft::Bitmap => IndexBuildSpec::Bitmap,
            IndexTypeDraft::FullText => IndexBuildSpec::FullText,
        })
    }
}

/// What the form needs to know about the panel to build an intent.
#[derive(Debug, Clone, Copy)]
pub struct IntentContext<'a> {
    pub writable: bool,
    pub historical: bool,
    pub support: &'a MaintenanceSupport,
    pub index_count: usize,
}

/// Empty (the engine names it) or ASCII letters, digits, `_` and `-`.
pub fn index_name_is_valid(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || (trimmed.len() <= MAX_INDEX_NAME_LENGTH
            && trimmed.chars().all(|character| {
                character.is_ascii_alphanumeric() || character == '_' || character == '-'
            }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lance::view_model::SearchVectorColumn;

    fn schema() -> LabSchema {
        LabSchema {
            resolved_version: 4,
            columns: Vec::new(),
            vector_columns: vec![SearchVectorColumn {
                path: "vector".into(),
                dimensions: 8,
            }],
            id_columns: vec!["id".into()],
            text_columns: vec!["id".into(), "title".into()],
            binary_columns: vec![],
            scalar_columns: vec!["id".into(), "title".into(), "price".into()],
        }
    }

    fn ctx(writable: bool, historical: bool) -> IntentContext<'static> {
        static SUPPORT: std::sync::OnceLock<MaintenanceSupport> = std::sync::OnceLock::new();
        IntentContext {
            writable,
            historical,
            support: SUPPORT.get_or_init(|| MaintenanceSupport::assumed(true)),
            index_count: 1,
        }
    }

    fn form() -> MaintenanceForm {
        let mut form = MaintenanceForm::default();
        form.set_schema(&schema());
        form
    }

    #[test]
    fn index_types_offer_the_columns_they_can_index() {
        let schema = schema();
        assert_eq!(
            IndexTypeDraft::IvfFlat.column_candidates(&schema),
            vec!["vector"]
        );
        assert_eq!(
            IndexTypeDraft::BTree.column_candidates(&schema),
            vec!["id", "title", "price"]
        );
        assert_eq!(
            IndexTypeDraft::FullText.column_candidates(&schema),
            vec!["id", "title", "price"]
        );
    }

    #[test]
    fn switching_types_keeps_a_still_valid_column_or_falls_back() {
        let mut form = form();
        assert_eq!(form.column.as_deref(), Some("vector"));
        form.set_index_type(IndexTypeDraft::BTree, Some(&schema()));
        assert_eq!(form.column.as_deref(), Some("id"));
        form.column = Some("price".into());
        form.set_index_type(IndexTypeDraft::Bitmap, Some(&schema()));
        assert_eq!(form.column.as_deref(), Some("price"));
        form.set_index_type(IndexTypeDraft::IvfFlat, Some(&schema()));
        assert_eq!(form.column.as_deref(), Some("vector"));
    }

    #[test]
    fn create_index_intents_carry_the_type_specific_spec() {
        let mut form = form();
        form.num_partitions = " 32 ".into();
        form.index_name = "title_vector".into();
        form.metric = sqlly_lance::DistanceMetric::Cosine;
        let intent = form
            .intent("items", Some(&schema()), ctx(true, false))
            .unwrap();
        assert_eq!(
            intent,
            CatalogIntent::CreateIndex {
                table: "items".into(),
                column: "vector".into(),
                name: Some("title_vector".into()),
                spec: IndexBuildSpec::IvfFlat {
                    num_partitions: 32,
                    metric: sqlly_lance::DistanceMetric::Cosine,
                },
            }
        );

        form.set_index_type(IndexTypeDraft::BTree, Some(&schema()));
        let intent = form
            .intent("items", Some(&schema()), ctx(true, false))
            .unwrap();
        assert_eq!(
            intent,
            CatalogIntent::CreateIndex {
                table: "items".into(),
                column: "id".into(),
                name: Some("title_vector".into()),
                spec: IndexBuildSpec::BTree,
            }
        );
    }

    #[test]
    fn drop_and_compact_intents_need_an_index_or_nothing() {
        let mut form = form();
        form.action = MaintenanceAction::DropIndex;
        assert_eq!(
            form.intent("items", Some(&schema()), ctx(true, false))
                .err(),
            Some(MaintenanceValidation::IndexRequired)
        );
        form.existing_index = Some("items_vector_ivf_flat".into());
        assert_eq!(
            form.intent("items", Some(&schema()), ctx(true, false))
                .unwrap(),
            CatalogIntent::DropIndex {
                table: "items".into(),
                index_name: "items_vector_ivf_flat".into(),
            }
        );
        form.action = MaintenanceAction::CompactTable;
        assert_eq!(
            form.intent("items", None, ctx(true, false)).unwrap(),
            CatalogIntent::CompactTable {
                table: "items".into(),
            }
        );
    }

    #[test]
    fn read_only_and_historical_contexts_never_produce_an_intent() {
        let form = form();
        assert_eq!(
            form.intent("items", Some(&schema()), ctx(false, false))
                .err(),
            Some(MaintenanceValidation::ReadOnly)
        );
        assert_eq!(
            form.intent("items", Some(&schema()), ctx(true, true)).err(),
            Some(MaintenanceValidation::HistoricalCheckout)
        );
    }

    #[test]
    fn invalid_partitions_columns_and_names_are_rejected() {
        let mut form = form();
        form.num_partitions = "0".into();
        assert_eq!(
            form.intent("items", Some(&schema()), ctx(true, false))
                .err(),
            Some(MaintenanceValidation::Partitions)
        );
        form.num_partitions = "16".into();
        form.column = None;
        assert_eq!(
            form.intent("items", Some(&schema()), ctx(true, false))
                .err(),
            Some(MaintenanceValidation::ColumnRequired)
        );
        form.set_schema(&schema());
        form.index_name = "bad name".into();
        assert!(!index_name_is_valid(&form.index_name));
        assert_eq!(
            form.intent("items", Some(&schema()), ctx(true, false))
                .err(),
            Some(MaintenanceValidation::IndexName)
        );
        assert!(index_name_is_valid(""));
        assert!(index_name_is_valid("items-2_vector"));
        assert!(index_name_is_valid(&"a".repeat(MAX_INDEX_NAME_LENGTH)));
        assert!(!index_name_is_valid(&"a".repeat(MAX_INDEX_NAME_LENGTH + 1)));
    }

    #[test]
    fn types_round_trip_through_select_indices() {
        for index_type in IndexTypeDraft::ALL {
            assert_eq!(IndexTypeDraft::at(index_type.index()), Some(index_type));
        }
        assert_eq!(IndexTypeDraft::at(9), None);
    }

    #[test]
    fn optimize_intents_carry_scope_and_retrain() {
        let mut form = form();
        form.action = MaintenanceAction::OptimizeIndices;
        assert_eq!(
            form.intent("items", None, ctx(true, false)).unwrap(),
            CatalogIntent::OptimizeIndices {
                table: "items".into(),
                index_names: Vec::new(),
                retrain: false,
            }
        );
        let names = vec!["a_idx".to_owned(), "b_idx".to_owned()];
        form.select_optimize_scope(2, &names);
        form.retrain = true;
        assert_eq!(form.optimize_scope_index(&names), 2);
        assert_eq!(
            form.intent("items", None, ctx(true, false)).unwrap(),
            CatalogIntent::OptimizeIndices {
                table: "items".into(),
                index_names: vec!["b_idx".into()],
                retrain: true,
            }
        );
        form.select_optimize_scope(0, &names);
        assert_eq!(form.optimize_index, None);
        let mut no_indexes = ctx(true, false);
        no_indexes.index_count = 0;
        assert_eq!(
            form.intent("items", None, no_indexes).err(),
            Some(MaintenanceValidation::NoIndexes)
        );
    }

    #[test]
    fn a_dropped_index_falls_out_of_the_optimize_scope() {
        let mut form = MaintenanceForm {
            optimize_index: Some("gone".into()),
            ..MaintenanceForm::default()
        };
        form.set_indexes(&[]);
        assert_eq!(form.optimize_index, None);
    }

    #[test]
    fn server_managed_maintenance_hides_refresh_and_compaction() {
        use super::super::capability_model::Availability;
        use sqlly_lance::CapabilityState;

        let mut support = MaintenanceSupport::assumed(true);
        assert_eq!(
            MaintenanceAction::available(&support),
            MaintenanceAction::ALL.to_vec()
        );
        support.index_maintenance = Availability::new(CapabilityState::ServerManaged, None);
        assert_eq!(
            MaintenanceAction::available(&support),
            vec![MaintenanceAction::CreateIndex, MaintenanceAction::DropIndex]
        );
        let mut form = form();
        form.action = MaintenanceAction::CompactTable;
        form.set_support(&support);
        assert_eq!(form.action, MaintenanceAction::CreateIndex);
        form.action = MaintenanceAction::OptimizeIndices;
        let context = IntentContext {
            writable: true,
            historical: false,
            support: &support,
            index_count: 1,
        };
        assert_eq!(
            form.intent("items", None, context).err(),
            Some(MaintenanceValidation::ActionUnavailable)
        );
    }

    #[test]
    fn raw_lance_connections_cannot_preview_catalog_actions() {
        let support = MaintenanceSupport::assumed(false);
        let context = IntentContext {
            writable: true,
            historical: false,
            support: &support,
            index_count: 1,
        };
        assert_eq!(
            form().intent("items", Some(&schema()), context).err(),
            Some(MaintenanceValidation::CatalogNeedsLanceDb)
        );
    }

    #[test]
    fn estimate_targets_follow_the_create_form() {
        let mut form = form();
        assert_eq!(
            form.estimate_target(Some(&schema())).unwrap(),
            (
                "vector".to_owned(),
                IndexBuildSpec::IvfFlat {
                    num_partitions: 16,
                    metric: sqlly_lance::DistanceMetric::L2,
                }
            )
        );
        form.num_partitions = "x".into();
        assert_eq!(
            form.estimate_target(Some(&schema())).err(),
            Some(MaintenanceValidation::Partitions)
        );
        form.column = None;
        form.num_partitions = "16".into();
        assert_eq!(
            form.estimate_target(None).err(),
            Some(MaintenanceValidation::ColumnRequired)
        );
    }
}
