//! The reusable part of an import: how to read the file, the mapping and the
//! answers. Saved in the import wizard's own profile file, so a profile made
//! in one place works in the other.

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::profile::ColumnProfile;
use super::source::{FileKind, Format};
use super::{ColumnPlan, Rules, Settings, TargetTable, ValueType};

/// What this module's data is called inside a wizard profile.
pub const PROFILE_FIELD: &str = "staged";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Template {
    pub format: Format,
    pub settings: Settings,
    /// Source columns whose type is worked out again for each file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_types: Vec<String>,
}

/// How a template met a file whose columns have changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Drift {
    /// Mapped in the template, not in the file.
    pub missing: Vec<String>,
    /// In the file, unknown to the template. Left out of the load.
    pub new: Vec<String>,
}

fn same(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

impl Template {
    pub fn new(format: &Format, settings: &Settings) -> Self {
        Self {
            format: format.clone(),
            settings: settings.clone(),
            auto_types: Vec::new(),
        }
    }

    /// Read a saved profile: this module's data when it is there, else the
    /// wizard's own fields.
    pub fn from_profile(profile: &Json) -> Option<Self> {
        if let Some(staged) = profile.get(PROFILE_FIELD).filter(|v| !v.is_null()) {
            return serde_json::from_value(staged.clone()).ok();
        }
        let text = |key: &str| profile.get(key).and_then(Json::as_str).unwrap_or_default();
        let flag = |key: &str| profile.get(key).and_then(Json::as_bool).unwrap_or(false);
        let sources: Vec<&str> = profile
            .get("sourceColumns")?
            .as_array()?
            .iter()
            .filter_map(Json::as_str)
            .collect();
        let mapping: Vec<&str> = text("mappingSpec").split(',').map(str::trim).collect();
        let types: Vec<&str> = text("typesSpec").split(',').map(str::trim).collect();
        let mut auto_types = Vec::new();
        let columns = sources
            .iter()
            .enumerate()
            .map(|(i, source)| {
                let mut plan = ColumnPlan::text(*source);
                match mapping.get(i).copied().unwrap_or_default() {
                    "" => {}
                    "-" => plan.target = None,
                    target => plan.target = Some(target.to_string()),
                }
                match types.get(i).and_then(|name| ValueType::from_id(name)) {
                    Some(ty) => plan.ty = ty,
                    None => auto_types.push((*source).to_string()),
                }
                plan
            })
            .collect();
        let scope = profile.get("scope");
        let place = |key: &str| {
            scope
                .and_then(|scope| scope.get(key))
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let sheet = profile
            .get("sheet")
            .and_then(Json::as_str)
            .map(str::to_string);
        let mut rules = Rules::default();
        let token = text("nullToken");
        if !token.is_empty() && !rules.null_tokens.iter().any(|known| known == token) {
            rules.null_tokens.push(token.to_string());
        }
        Some(Self {
            format: Format {
                kind: if sheet.is_some() {
                    FileKind::Excel
                } else {
                    FileKind::Delimited
                },
                encoding: None,
                delimiter: text("delimiter").chars().next(),
                has_header: flag("hasHeader"),
                skip_rows: 0,
                sheet,
            },
            settings: Settings {
                rules,
                columns,
                target: TargetTable {
                    schema: place("schema"),
                    table: place("table"),
                    create: flag("createTable"),
                },
            },
            auto_types,
        })
    }

    /// The settings for a file whose columns have these profiles.
    pub fn apply(&self, profiles: &[ColumnProfile], epoch_1904: bool) -> (Settings, Drift) {
        let mut drift = Drift::default();
        let columns = profiles
            .iter()
            .map(|profile| {
                let known = self
                    .settings
                    .columns
                    .iter()
                    .find(|plan| same(&plan.source, &profile.name));
                let Some(known) = known else {
                    drift.new.push(profile.name.clone());
                    let mut plan = profile.suggest();
                    plan.target = None;
                    return plan;
                };
                if self.auto_types.iter().any(|name| same(name, &known.source)) {
                    let mut plan = profile.suggest();
                    plan.target.clone_from(&known.target);
                    return plan;
                }
                let mut plan = known.clone();
                plan.source.clone_from(&profile.name);
                // An answer given for an earlier file holds until this file
                // proves the opposite. Then the question is open again.
                if let Some(proof) = profile.proven_order()
                    && plan.date_order.is_some_and(|order| order != proof)
                {
                    plan.date_order = None;
                }
                if let Some(proof) = profile.proven_style()
                    && plan.number.is_some_and(|style| style != proof)
                {
                    plan.number = None;
                }
                plan
            })
            .collect();
        drift.missing = self
            .settings
            .mapped()
            .filter(|(_, plan)| !profiles.iter().any(|p| same(&p.name, &plan.source)))
            .map(|(_, plan)| plan.source.clone())
            .collect();
        let mut settings = Settings {
            columns,
            ..self.settings.clone()
        };
        settings.rules.epoch_1904 = epoch_1904;
        (settings, drift)
    }
}

/// The template saved under `name` in the wizard's profile file. `None` when
/// there is none; the first when two targets share the name.
pub fn find_saved(profiles_file: &str, name: &str) -> Result<Option<Template>, serde_json::Error> {
    let store: Json = serde_json::from_str(profiles_file)?;
    Ok(store
        .get("profiles")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .find(|profile| {
            profile
                .get("name")
                .and_then(Json::as_str)
                .is_some_and(|known| same(known, name))
        })
        .and_then(Template::from_profile))
}

#[cfg(test)]
mod tests {
    use super::super::{Cell, DateOrder};
    use super::*;

    fn profile(name: &str, value: &str) -> ColumnProfile {
        let mut out = ColumnProfile::new(name);
        out.add(2, &Cell::Text(value.into()), &Rules::default(), false);
        out
    }

    fn template() -> Template {
        let mut day = ColumnPlan::text("Day");
        day.ty = ValueType::Date;
        day.date_order = Some(DateOrder::DayFirst);
        let settings = Settings {
            columns: vec![day, ColumnPlan::text("Gone")],
            ..Settings::default()
        };
        let format = Format {
            kind: FileKind::Delimited,
            encoding: None,
            delimiter: Some(','),
            has_header: true,
            skip_rows: 0,
            sheet: None,
        };
        Template::new(&format, &settings)
    }

    #[test]
    fn changed_columns_are_reported_not_hidden() {
        let profiles = [profile("day", "03/04/2024"), profile("New", "x")];
        let (settings, drift) = template().apply(&profiles, false);
        assert_eq!(drift.missing, ["Gone"]);
        assert_eq!(drift.new, ["New"]);
        assert_eq!(settings.columns[0].date_order, Some(DateOrder::DayFirst));
        assert_eq!(settings.columns[1].target, None);
    }

    #[test]
    fn an_old_answer_does_not_override_this_files_proof() {
        let (settings, _) = template().apply(&[profile("Day", "04/25/2024")], false);
        assert_eq!(settings.columns[0].date_order, None);
    }

    #[test]
    fn a_wizard_profile_works_here() {
        let store = r#"{"profiles":[{"id":"x","name":"Feed","scope":{"schema":"dbo","table":"orders"},
            "delimiter":";","hasHeader":true,"sheet":null,"nullToken":"n/a",
            "mappingSpec":"order_id, -","typesSpec":"int, auto","createTable":true,
            "bulkInsert":false,"sourceColumns":["Order","Note"],"isDefault":false}]}"#;
        let found = find_saved(store, "feed").unwrap().unwrap();
        assert_eq!(found.format.delimiter, Some(';'));
        assert_eq!(found.settings.target.label(), "dbo.orders");
        assert_eq!(
            found.settings.columns[0].target.as_deref(),
            Some("order_id")
        );
        assert_eq!(found.settings.columns[0].ty, ValueType::Integer);
        assert_eq!(found.settings.columns[1].target, None);
        assert_eq!(found.auto_types, ["Note"]);
        assert!(found.settings.rules.null_tokens.contains(&"n/a".into()));
        assert!(find_saved(store, "other").unwrap().is_none());
    }

    #[test]
    fn a_saved_template_survives_the_round_trip() {
        let template = template();
        let store = serde_json::json!({
            "profiles": [{"name": "a", "staged": template}]
        });
        assert_eq!(find_saved(&store.to_string(), "A").unwrap(), Some(template));
    }
}
