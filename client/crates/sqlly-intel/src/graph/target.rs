//! What SQL is generated for: a native graph dialect, or plain relational
//! SQL in one dialect family (the recursive-CTE fallback, feature 16).

use serde::{Deserialize, Serialize};
use sqlly_lang::graph::{GraphDialect, GraphEngineProfile};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GraphTarget {
    Native(GraphDialect),
    Relational(Dialect),
}

impl GraphTarget {
    pub fn sql_dialect(self) -> Option<Dialect> {
        match self {
            GraphTarget::Native(d) => d.sql_dialect(),
            GraphTarget::Relational(d) => Some(d),
        }
    }

    pub fn native(self) -> Option<GraphDialect> {
        match self {
            GraphTarget::Native(d) => Some(d),
            GraphTarget::Relational(_) => None,
        }
    }

    /// The preferred target for a resolved profile: the first native
    /// dialect, else the relational fallback when the engine has recursive
    /// CTEs, else `None`.
    pub fn for_profile(db: DatabaseType, profile: &GraphEngineProfile) -> Option<GraphTarget> {
        match profile.primary() {
            Some(d) => Some(GraphTarget::Native(d)),
            None if profile.cte_fallback => Some(GraphTarget::Relational(db.family())),
            None => None,
        }
    }
}
