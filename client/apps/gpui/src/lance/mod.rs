pub mod model;

#[cfg(not(target_arch = "wasm32"))]
mod backend;
#[cfg(not(target_arch = "wasm32"))]
pub mod detective;
#[cfg(not(target_arch = "wasm32"))]
mod grid_fill;
#[cfg(not(target_arch = "wasm32"))]
pub mod index_lab;
#[cfg(not(target_arch = "wasm32"))]
pub mod ingestion;
#[cfg(not(target_arch = "wasm32"))]
pub mod inner_tabs;
#[cfg(not(target_arch = "wasm32"))]
mod lab_backend;
#[cfg(not(target_arch = "wasm32"))]
pub mod maintenance;
#[cfg(not(target_arch = "wasm32"))]
pub mod management;
#[cfg(not(target_arch = "wasm32"))]
pub mod management_backend;
#[cfg(not(target_arch = "wasm32"))]
mod management_model;
#[cfg(not(target_arch = "wasm32"))]
mod management_native;
#[cfg(not(target_arch = "wasm32"))]
pub mod media_explorer;
#[cfg(not(target_arch = "wasm32"))]
pub mod observatory;
#[cfg(not(target_arch = "wasm32"))]
mod op_host;
#[cfg(not(target_arch = "wasm32"))]
pub mod projects;
#[cfg(not(target_arch = "wasm32"))]
mod query_input_model;
#[cfg(not(target_arch = "wasm32"))]
mod query_input_ui;
#[cfg(not(target_arch = "wasm32"))]
mod retrieval_backend;
#[cfg(not(target_arch = "wasm32"))]
pub mod search_lab;
#[cfg(not(target_arch = "wasm32"))]
pub mod search_playground;
#[cfg(not(target_arch = "wasm32"))]
mod tab_fit;
#[cfg(not(target_arch = "wasm32"))]
mod theme;
#[cfg(not(target_arch = "wasm32"))]
pub mod time_machine;
#[cfg(not(target_arch = "wasm32"))]
pub mod time_machine_model;
#[cfg(not(target_arch = "wasm32"))]
pub mod traces;
#[cfg(not(target_arch = "wasm32"))]
mod view;
#[cfg(not(target_arch = "wasm32"))]
mod view_model;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod view_support;

#[cfg(not(target_arch = "wasm32"))]
pub use backend::{BackendError, LanceBackend, NativeLanceBackend, SearchRows, TableRows};
#[cfg(not(target_arch = "wasm32"))]
pub use index_lab::{IndexLabEvent, IndexLabView};
#[cfg(not(target_arch = "wasm32"))]
pub use maintenance::{LanceMaintenanceView, MaintenanceEvent};
#[cfg(not(target_arch = "wasm32"))]
pub use management::{LanceManagementEvent, LanceManagementView};
#[cfg(not(target_arch = "wasm32"))]
pub use management_native::{NativeHistoryBackend, NativeTransferBackend};
#[cfg(not(target_arch = "wasm32"))]
pub use media_explorer::MediaExplorerView;
#[cfg(not(target_arch = "wasm32"))]
pub use observatory::{ObservatoryEvent, ObservatoryView};
#[cfg(not(target_arch = "wasm32"))]
pub use retrieval_backend::{
    NativeRetrievalBackend, dataset_ref, default_id_column, native_backend, preset_directory,
    resolved_dataset_for_schema, retrieval_model, search_run_from_native, suite_for_run,
};
#[cfg(not(target_arch = "wasm32"))]
pub use time_machine::{LanceTimeMachineEvent, LanceTimeMachineView};
/// Per profile and table semantic column roles (ID, text, vector, media):
/// user overrides persisted by the Overview tab, falling back to labelled
/// inferences. Other panels read these as their defaults.
#[cfg(not(target_arch = "wasm32"))]
pub use view::roles::{
    ResolvedRoles, RoleOverrides, RoleSource, SemanticRole, semantic_role_overrides, semantic_roles,
};
#[cfg(not(target_arch = "wasm32"))]
pub use view::{LanceTableEvent, LanceTableView};
#[cfg(not(target_arch = "wasm32"))]
pub use view_model::{LanceErrorKind, OperationPhase, SchemaViewModel, SearchFormModel};
