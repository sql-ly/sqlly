//! A job's parameters: plain values, typed values and references to
//! secrets. They are bound by the notebook parameter code, which writes each
//! as a literal for the engine.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlly_core::DatabaseType;

use crate::notebook::params::{
    FixedClock, ParamType, ParamValue, ParameterDef, ResolvedParams, bind_sql, find_preset,
    from_json, parse_text, resolve_preset,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Parameter {
    Secret {
        secret: SecretSource,
    },
    /// `value` may be a date word such as `yesterday` for a date.
    Typed {
        #[serde(rename = "type")]
        kind: ParamType,
        value: Value,
    },
    Plain(Value),
}

/// Where a secret value is read when the job runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretSource {
    Env(String),
    File(PathBuf),
    /// Saved with `jobs secret set`.
    Keyring(String),
}

/// The values of one run. No `Debug`: some are secret.
#[derive(Clone, Default)]
pub struct Resolved {
    defs: Vec<ParameterDef>,
    values: ResolvedParams,
    /// Text that must not appear in errors, logs or messages.
    secrets: Vec<String>,
}

pub fn check_name(name: &str) -> Result<(), String> {
    let mut bytes = name.bytes();
    let fine = name.len() <= 64
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if fine {
        Ok(())
    } else {
        Err(format!(
            "'{}' is not a usable parameter name; use letters, digits and _",
            name.escape_debug()
        ))
    }
}

fn read_secret(source: &SecretSource, folder: &Path) -> Result<String, String> {
    match source {
        SecretSource::Env(name) => {
            std::env::var(name).map_err(|_| format!("the environment variable {name} is not set"))
        }
        SecretSource::File(path) => {
            let path = folder.join(path);
            std::fs::read_to_string(&path)
                .map(|text| text.trim_end_matches(['\r', '\n']).to_string())
                .map_err(|e| format!("{} could not be read: {e}", path.display()))
        }
        SecretSource::Keyring(name) => crate::delivery::secret::read(name)?
            .ok_or_else(|| format!("the secret '{name}' is not in the credential store")),
    }
}

fn plain_type(value: &Value) -> Option<ParamType> {
    match value {
        Value::String(_) => Some(ParamType::String),
        Value::Bool(_) => Some(ParamType::Boolean),
        Value::Number(n) if n.is_i64() => Some(ParamType::Integer),
        Value::Number(_) => Some(ParamType::Decimal),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// Read every value. `given` are the caller's `name=value` pairs, which
/// replace the file's. `now` is on the job's own clock, for `yesterday`.
/// Blocking: a secret may come from the credential store.
pub fn resolve(
    params: &BTreeMap<String, Parameter>,
    given: &[(String, String)],
    folder: &Path,
    now: NaiveDateTime,
) -> Result<Resolved, String> {
    if let Some((name, _)) = given.iter().find(|(name, _)| !params.contains_key(name)) {
        return Err(format!("the job has no parameter '{name}'"));
    }
    let mut out = Resolved::default();
    for (name, parameter) in params {
        let given = given.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v);
        let say = |e: crate::notebook::ParamError| {
            format!("parameter '{name}': {}", e.message().fallback())
        };
        let (mut def, value) = match parameter {
            Parameter::Secret { secret } => {
                if given.is_some() {
                    return Err(format!(
                        "parameter '{name}' is a secret and cannot be given on the command line"
                    ));
                }
                let text =
                    read_secret(secret, folder).map_err(|e| format!("parameter '{name}': {e}"))?;
                out.secrets.push(text.clone());
                (
                    ParameterDef::new(name.clone(), ParamType::String),
                    ParamValue::Text(text),
                )
            }
            Parameter::Typed { kind, value } => {
                if matches!(kind, ParamType::SecretRef | ParamType::Unknown(_)) {
                    return Err(format!("parameter '{name}' has an unknown type"));
                }
                let def = ParameterDef::new(name.clone(), kind.clone());
                let text = given.map(String::as_str).or(value.as_str());
                let preset = text.and_then(|text| find_preset(&def, text));
                let value = match (preset, given) {
                    (Some(preset), _) if is_date(kind) => {
                        resolve_preset(&def, &preset, &FixedClock(now)).map_err(say)?
                    }
                    (_, Some(text)) => parse_text(&def, text).map_err(say)?,
                    (_, None) => from_json(&def, value).map_err(say)?,
                };
                (def, value)
            }
            Parameter::Plain(value) => {
                let kind = plain_type(value).ok_or_else(|| {
                    format!("parameter '{name}' must be text, a number or true/false")
                })?;
                let def = ParameterDef::new(name.clone(), kind);
                let value = match given {
                    Some(text) => parse_text(&def, text),
                    None => from_json(&def, value),
                }
                .map_err(say)?;
                (def, value)
            }
        };
        def.sensitive = matches!(parameter, Parameter::Secret { .. });
        out.values.values.insert(name.clone(), value);
        out.defs.push(def);
    }
    Ok(out)
}

fn is_date(kind: &ParamType) -> bool {
    matches!(kind, ParamType::Date | ParamType::DateRange)
}

impl Resolved {
    pub fn bind(&self, database: DatabaseType, sql: &str) -> Result<String, String> {
        bind_sql(database, sql, &self.defs, &self.values)
            .map(|bound| bound.sql)
            .map_err(|e| self.scrub(e.message().fallback()))
    }

    /// `text` with `{name}` filled in. A secret is refused: other programs
    /// can read a command line.
    pub fn fill(&self, text: &str) -> Result<String, String> {
        let mut out = text.to_string();
        for def in &self.defs {
            let slot = format!("{{{}}}", def.name);
            if !out.contains(&slot) {
                continue;
            }
            if def.sensitive {
                return Err(format!(
                    "the secret '{}' cannot be put on a command line; read it from the environment variable {}",
                    def.name,
                    env_name(&def.name)
                ));
            }
            out = out.replace(&slot, &self.text(&def.name));
        }
        Ok(out)
    }

    fn text(&self, name: &str) -> String {
        match self.values.get(name).map(ParamValue::to_json) {
            Some(Value::String(text)) => text,
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        }
    }

    /// Every value for a child process, as `SQLLY_PARAM_<NAME>`.
    pub fn environment(&self) -> Vec<(String, String)> {
        self.defs
            .iter()
            .map(|def| (env_name(&def.name), self.text(&def.name)))
            .collect()
    }

    /// `text` without any secret value.
    pub fn scrub(&self, text: &str) -> String {
        let mut secrets: Vec<&String> = self.secrets.iter().filter(|s| !s.is_empty()).collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut out = text.to_string();
        for secret in secrets {
            out = out.replace(secret.as_str(), "[secret]");
            // As it stands inside an SQL literal.
            out = out.replace(&secret.replace('\'', "''"), "[secret]");
        }
        out
    }
}

pub fn env_name(name: &str) -> String {
    format!("SQLLY_PARAM_{}", name.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 12, 27)
            .unwrap()
            .and_hms_opt(7, 0, 0)
            .unwrap()
    }

    fn params(json: serde_json::Value) -> BTreeMap<String, Parameter> {
        serde_json::from_value(json).unwrap()
    }

    fn resolved(json: serde_json::Value, given: &[(&str, &str)]) -> Result<Resolved, String> {
        let given: Vec<(String, String)> = given
            .iter()
            .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
            .collect();
        resolve(&params(json), &given, Path::new("."), now())
    }

    #[test]
    fn values_are_bound_as_literals_never_as_sql() {
        let values = resolved(
            serde_json::json!({
                "name": "O'Brien'; DROP TABLE x --",
                "n": 5,
                "day": {"type": "date", "value": "yesterday"}
            }),
            &[],
        )
        .unwrap();
        let sql = values
            .bind(
                DatabaseType::Postgres,
                "select * from t where a = :name and b = :n and c = :day",
            )
            .unwrap();
        assert!(sql.contains("'O''Brien''; DROP TABLE x --'"), "{sql}");
        assert!(sql.contains("b = 5"), "{sql}");
        assert!(sql.contains("2026-12-26"), "{sql}");
    }

    #[test]
    fn a_given_value_replaces_the_files_and_unknown_names_are_refused() {
        let values = resolved(serde_json::json!({"n": 5}), &[("n", "7")]).unwrap();
        assert_eq!(values.fill("top {n}").unwrap(), "top 7");
        assert!(resolved(serde_json::json!({"n": 5}), &[("n", "x")]).is_err());
        assert!(resolved(serde_json::json!({"n": 5}), &[("m", "7")]).is_err());
    }

    #[test]
    fn a_secret_stays_out_of_command_lines_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pin"), "s3cr'et\n").unwrap();
        let params = params(serde_json::json!({"pin": {"secret": {"file": "pin"}}}));
        let values = resolve(&params, &[], dir.path(), now()).ok().unwrap();
        assert!(values.fill("--password {pin}").is_err());
        let scrubbed = values.scrub("near 's3cr''et': bad s3cr'et");
        assert!(!scrubbed.contains("s3cr"), "{scrubbed}");
        assert_eq!(
            values.environment(),
            [("SQLLY_PARAM_PIN".to_string(), "s3cr'et".to_string())]
        );
        let given = [("pin".to_string(), "x".to_string())];
        assert!(resolve(&params, &given, dir.path(), now()).is_err());
    }
}
