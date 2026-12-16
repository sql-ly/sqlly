#[cfg(not(target_arch = "wasm32"))]
pub mod detective;
mod export;
#[cfg(not(target_arch = "wasm32"))]
pub mod lab;
#[cfg(not(target_arch = "wasm32"))]
pub mod query_input;
#[cfg(not(target_arch = "wasm32"))]
pub mod saved_search;
mod store;

pub use export::evaluation_junit;
#[cfg(not(target_arch = "wasm32"))]
pub use store::{JsonlRunStore, SEARCH_RUNS_FILE_NAME};
pub use store::{MemoryRunStore, Result as RunStoreResult, RunStore, RunStoreError};
