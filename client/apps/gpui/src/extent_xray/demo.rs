//! Debug builds only: `SQLLY_DEBUG_EXTENT_XRAY=1` answers the X-ray's two
//! commands from the parser fixtures so the tab can be screenshotted
//! without a cluster. Compiled out of release and test builds.

use super::fixture;
use super::model::FetchError;
use super::run::Fetched;

pub const DATABASE: &str = fixture::DEMO_DATABASE;
pub const TABLE: &str = fixture::DEMO_TABLE;
/// The cluster the header names while the fixture stands in for one, in
/// place of the active connection's (the data is not from it).
pub const CLUSTER: &str = fixture::DEMO_CLUSTER;

pub fn enabled() -> bool {
    std::env::var_os("SQLLY_DEBUG_EXTENT_XRAY").is_some()
}

pub fn fetch(extents: bool) -> Result<Fetched, FetchError> {
    let text = if extents {
        fixture::EXTENTS_UNHEALTHY
    } else {
        fixture::DETAILS
    };
    Ok(Fetched {
        table: fixture::raw_table(text),
        truncated: false,
    })
}
