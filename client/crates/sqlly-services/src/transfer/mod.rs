#[cfg(not(target_arch = "wasm32"))]
mod place;
#[cfg(not(target_arch = "wasm32"))]
pub mod run;
#[cfg(not(target_arch = "wasm32"))]
pub mod sink;
#[cfg(not(target_arch = "wasm32"))]
mod times;

pub mod plan;
