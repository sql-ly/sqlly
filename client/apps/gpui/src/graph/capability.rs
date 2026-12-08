//! Graph feature gating for GPUI surfaces, in the same shape as
//! [`crate::capabilities::Capability`]: menus and panels ask
//! [`graph_feature`] and show the returned reason on disabled actions.
//!
//! Unlike the engine capabilities, graph support depends on what the server
//! has installed (PostgreSQL 19, the AGE extension, the FalkorDB module…),
//! so the answer takes the probed [`GraphEngineProfile`]; `None` means the
//! probe has not run yet for this connection.

use sqlly_lang::graph::{GraphEngineProfile, GraphFeature};

use crate::capabilities::Capability;

// The first slice that gates a graph action removes this allow.
#[allow(dead_code)]
pub fn graph_feature(profile: Option<&GraphEngineProfile>, feature: GraphFeature) -> Capability {
    match profile {
        None => Capability::Unavailable("graph.capability.reason_not_detected"),
        Some(p) if p.supports(feature) => Capability::Available,
        Some(_) => Capability::Unavailable("graph.capability.reason_unsupported"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::graph::{GraphProbe, resolve_graph_profile};
    use sqlly_lang::sqlmodel::DatabaseType;

    #[test]
    fn gating_follows_the_profile() {
        assert_eq!(
            graph_feature(None, GraphFeature::ResultGraphView).reason_key(),
            Some("graph.capability.reason_not_detected")
        );
        let mysql = resolve_graph_profile(DatabaseType::MySql, &GraphProbe::default());
        assert!(graph_feature(Some(&mysql), GraphFeature::CteRewrite).is_available());
        assert_eq!(
            graph_feature(Some(&mysql), GraphFeature::Grammar).reason_key(),
            Some("graph.capability.reason_unsupported")
        );
    }
}
