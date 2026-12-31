//! Ways to live with, or remove, duplicate rows. Kusto has no unique keys,
//! so each way pays somewhere: at query time, at load time or in storage.
//!
//! <https://learn.microsoft.com/azure/data-explorer/dealing-with-duplicates>

use crate::text::{entity, string_literal};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Recipe {
    /// Count the duplicates; often there are too few to act on.
    Measure,
    /// A function that keeps the newest row per key when queried.
    AtQueryTime,
    /// A materialized view that keeps the newest row per key.
    MaterializedView,
    /// Refuse a load that already happened, by a name given to it.
    AtLoadTime,
    /// Find the keys that repeat, then delete their older rows.
    SoftDelete,
}

impl Recipe {
    pub const ALL: [Self; 5] = [
        Self::Measure,
        Self::AtQueryTime,
        Self::MaterializedView,
        Self::AtLoadTime,
        Self::SoftDelete,
    ];
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dedup {
    pub table: String,
    pub keys: Vec<String>,
    /// Which duplicate wins; the load time when empty.
    pub newest_by: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DedupIssue {
    MissingTable,
    MissingKeys,
}

impl Dedup {
    /// Column names out of a comma-separated list.
    pub fn keys_from(text: &str) -> Vec<String> {
        text.split(',')
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_string)
            .collect()
    }

    pub fn issues(&self) -> Vec<DedupIssue> {
        let mut out = Vec::new();
        if self.table.trim().is_empty() {
            out.push(DedupIssue::MissingTable);
        }
        if self.keys.is_empty() {
            out.push(DedupIssue::MissingKeys);
        }
        out
    }

    pub fn script(&self, recipe: Recipe) -> String {
        let table = entity(self.table.trim());
        let named = |suffix: &str| entity(&format!("{}_{suffix}", self.table.trim()));
        let keys: Vec<String> = self.keys.iter().map(|k| entity(k)).collect();
        let keys = keys.join(", ");
        // `arg_max(ingestion_time(), *)` names its first column
        // `$IngestionTime`, which a materialized view refuses.
        let named_newest = match self.newest_by.trim() {
            "" => "LoadedAt = ingestion_time()".to_string(),
            column => entity(column),
        };
        // The load time is a datetime; a column's type is not known here.
        let (newest, bound) = match self.newest_by.trim() {
            "" => ("ingestion_time()".to_string(), "datetime(<Newest>)"),
            column => (entity(column), "<Newest>"),
        };
        match recipe {
            Recipe::Measure => format!(
                "{table}\n| summarize Copies = count() by {keys}\n| summarize Keys = count(), RepeatedKeys = countif(Copies > 1), ExtraRows = sum(Copies - 1)"
            ),
            Recipe::AtQueryTime => format!(
                ".create-or-alter function {}() {{\n    {table}\n    | summarize arg_max({named_newest}, *) by {keys}\n}}",
                named("Unique")
            ),
            Recipe::MaterializedView => format!(
                ".create materialized-view with (lookback=1d) {} on table {table}\n{{\n    {table}\n    | summarize arg_max({named_newest}, *) by {keys}\n}}",
                named("Latest")
            ),
            Recipe::AtLoadTime => format!(
                ".append {table} with (ingestIfNotExists={0}, tags={1}) <|\n<query>",
                string_literal("[\"<name of this load>\"]"),
                string_literal("[\"ingest-by:<name of this load>\"]")
            ),
            // The command's predicate takes only `extend`, `where` and
            // `project`, so the rows cannot be worked out inside it.
            Recipe::SoftDelete => {
                let matches: Vec<String> = self
                    .keys
                    .iter()
                    .map(|key| format!("{} == <value>", entity(key)))
                    .collect();
                format!(
                    "// Two steps. Select one at a time and run it: the tab as a whole is refused.\n//\n// 1. Find the keys that repeat, and the newest row of each.\n{table}\n| summarize Copies = count(), Newest = max({newest}) by {keys}\n| where Copies > 1\n\n// 2. Fill in the values of one key. whatif=true deletes nothing: it shows how many\n// records would go. Write <Newest> as a literal of its type, such as\n// datetime(2026-01-31T10:00:00Z) or 42. Rows that share the newest value all stay.\n// Change whatif to false to delete them. That cannot be undone.\n.delete table {table} records with (whatif=true) <|\n{table}\n| where {}\n| where {newest} < {bound}",
                    matches.join(" and ")
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dedup() -> Dedup {
        Dedup {
            table: "T".into(),
            keys: Dedup::keys_from(" id, it's ,,"),
            newest_by: "at".into(),
        }
    }

    #[test]
    fn keys_are_quoted_everywhere() {
        assert_eq!(dedup().keys, ["id", "it's"]);
        for recipe in Recipe::ALL {
            let script = dedup().script(recipe);
            assert!(script.contains("['T']"), "{script}");
            if recipe != Recipe::AtLoadTime {
                assert!(script.contains(r"['id'], ['it\'s']"), "{script}");
            }
        }
        assert_eq!(
            Dedup::default().issues(),
            [DedupIssue::MissingTable, DedupIssue::MissingKeys]
        );
    }

    #[test]
    fn a_blank_newest_column_means_the_load_time() {
        let mut dedup = dedup();
        assert!(
            dedup
                .script(Recipe::MaterializedView)
                .contains("arg_max(['at'], *)")
        );
        dedup.newest_by = " ".into();
        for recipe in [Recipe::AtQueryTime, Recipe::MaterializedView] {
            let script = dedup.script(recipe);
            assert!(
                script.contains("arg_max(LoadedAt = ingestion_time(), *)"),
                "{script}"
            );
        }
    }

    #[test]
    fn deleting_fits_any_column_type_and_mentions_ties() {
        let mut dedup = dedup();
        let script = dedup.script(Recipe::SoftDelete);
        assert!(script.ends_with("| where ['at'] < <Newest>"), "{script}");
        assert!(script.contains("share the newest value all stay"));
        dedup.newest_by.clear();
        let script = dedup.script(Recipe::SoftDelete);
        assert!(script.ends_with("| where ingestion_time() < datetime(<Newest>)"));
    }

    #[test]
    fn deleting_starts_as_a_dry_run() {
        let script = dedup().script(Recipe::SoftDelete);
        assert!(script.contains("whatif=true) <|"));
        assert!(script.starts_with("// Two steps. Select one at a time"));
        assert!(!script.contains("whatif=false"));
    }
}
