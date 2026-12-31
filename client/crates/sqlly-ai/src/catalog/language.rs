//! The language a connection's queries are written in, for every prompt that
//! asks a model to write or read one.

use sqlly_lang::sqlmodel::DatabaseType;

use super::dax_generation::{DAX_RULES, extract_dax};
use super::kql_generation::{KQL_RULES, extract_kql};
use super::sql_generation::extract_sql;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WrittenLanguage {
    #[default]
    Sql,
    Kql,
    Dax,
}

impl WrittenLanguage {
    pub fn of(engine: DatabaseType) -> Self {
        if engine.is_kql() {
            Self::Kql
        } else if engine.is_dax() {
            Self::Dax
        } else {
            Self::Sql
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Sql => "SQL",
            Self::Kql => "KQL",
            Self::Dax => "DAX",
        }
    }

    /// The tag of a code block in it.
    pub fn fence(self) -> &'static str {
        match self {
            Self::Sql => "sql",
            Self::Kql => "kql",
            Self::Dax => "dax",
        }
    }

    /// How to write it, or `None` for SQL, whose dialect the caller names.
    pub fn rules(self) -> Option<&'static str> {
        match self {
            Self::Sql => None,
            Self::Kql => Some(KQL_RULES),
            Self::Dax => Some(DAX_RULES),
        }
    }

    /// The query in a model's answer.
    pub fn extract(self, answer: &str) -> String {
        match self {
            Self::Sql => extract_sql(answer),
            Self::Kql => extract_kql(answer),
            Self::Dax => extract_dax(answer),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_engine_has_its_language() {
        for (engine, name, fence) in [
            (DatabaseType::SqlServer, "SQL", "sql"),
            (DatabaseType::Postgres, "SQL", "sql"),
            (DatabaseType::Kusto, "KQL", "kql"),
            (DatabaseType::AnalysisServices, "DAX", "dax"),
        ] {
            let own = WrittenLanguage::of(engine);
            assert_eq!((own.name(), own.fence()), (name, fence));
            assert_eq!(own.rules().is_none(), own == WrittenLanguage::Sql);
            if let Some(rules) = own.rules() {
                assert!(rules.contains(&format!("Write {name}, never SQL")));
            }
            let answer = format!("Here:\n```{fence}\nq\n```");
            assert_eq!(own.extract(&answer), "q");
        }
    }
}
