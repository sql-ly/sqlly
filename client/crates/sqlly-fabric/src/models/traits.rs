//! Asking a semantic model whether it runs in Direct Lake mode, with
//! `TABLETRAITS()`. This is the documented way to see a fallback:
//! <https://learn.microsoft.com/en-us/fabric/fundamentals/direct-lake-how-it-works>
//! (read 2026-12-27). Only the column `DirectLakeFallbackInfo` is documented,
//! so every other column is optional here.

use serde::Serialize;
use serde_json::{Value, json};

use super::refreshes::dataset_url;
use crate::model::ResourceKey;
use crate::rest::{ApiError, FabricClient, FabricTransport, Method, Sleeper, classify};

pub const TABLE_TRAITS_QUERY: &str = "EVALUATE TABLETRAITS()";
const FALLBACK_COLUMN: &str = "directlakefallbackinfo";

/// What the model says about one of its tables.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TableTrait {
    pub table: Option<String>,
    /// The service's own word for the fallback; `None` when it sent nothing.
    pub fallback: Option<String>,
}

impl TableTrait {
    /// `Some(true)` when the model reports a fallback, `None` when it does
    /// not say.
    pub fn falls_back(&self) -> Option<bool> {
        self.fallback
            .as_deref()
            .map(|word| !word.eq_ignore_ascii_case("none"))
    }
}

fn service_error(v: &Value) -> Option<ApiError> {
    let error = v.get("error")?;
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.get("code").and_then(Value::as_str))
        .unwrap_or("the query failed");
    Some(ApiError::OperationFailed {
        message: message.to_string(),
    })
}

/// `{results:[{tables:[{rows:[{"[Column]": value}]}]}]}`. A reply without
/// the fallback column is an error, not an all-clear.
pub fn parse_table_traits(body: &str) -> Result<Vec<TableTrait>, ApiError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("query reply is not JSON: {e}")))?;
    let result = root.pointer("/results/0").unwrap_or(&Value::Null);
    let table = result.pointer("/tables/0").unwrap_or(&Value::Null);
    if let Some(error) = [&root, result, table].into_iter().find_map(service_error) {
        return Err(error);
    }
    let rows = table
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("query reply has no rows".into()))?;
    let mut saw_column = rows.is_empty();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows.iter().filter_map(Value::as_object) {
        // A key is `[Column]` or `Table[Column]`.
        let column = |key: &str| {
            key.rsplit('[')
                .next()
                .unwrap_or(key)
                .trim_end_matches(']')
                .to_ascii_lowercase()
        };
        let word = |v: &Value| match v {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        let find = |name: &str| row.iter().find(|(k, _)| column(k) == name).map(|(_, v)| v);
        let fallback = find(FALLBACK_COLUMN);
        saw_column |= fallback.is_some();
        out.push(TableTrait {
            table: ["tablename", "table", "name"]
                .into_iter()
                .find_map(|name| find(name).and_then(word)),
            fallback: fallback.and_then(word),
        });
    }
    if !saw_column {
        return Err(ApiError::InvalidResponse(
            "the reply has no DirectLakeFallbackInfo column".into(),
        ));
    }
    Ok(out)
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Runs [`TABLE_TRAITS_QUERY`] on the model. A read, though it is a POST:
    /// DAX queries cannot change a model. It uses a little capacity.
    pub async fn model_table_traits(&self, key: &ResourceKey) -> Result<Vec<TableTrait>, ApiError> {
        let url = format!("{}/executeQueries", dataset_url(self.base(), key));
        let body = json!({
            "queries": [{ "query": TABLE_TRAITS_QUERY }],
            "serializerSettings": { "includeNulls": true },
        })
        .to_string();
        let reply = self
            .retry_throttled(|| async {
                let reply = self
                    .send_with(Method::Post, &url, Some(body.clone()))
                    .await?;
                classify(&reply)?;
                Ok(reply)
            })
            .await?;
        parse_table_traits(&reply.body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_documented_column_decides_and_the_others_are_optional() {
        let body = r#"{"results":[{"tables":[{"rows":[
            {"[TableName]":"Sales","[DirectLakeFallbackInfo]":"None"},
            {"[TableName]":"Orders","[DirectLakeFallbackInfo]":"View"},
            {"[Other]":1,"[DirectLakeFallbackInfo]":null}]}]}]}"#;
        let traits = parse_table_traits(body).unwrap();
        assert_eq!(traits[0].falls_back(), Some(false));
        assert_eq!(traits[1].falls_back(), Some(true));
        assert_eq!(traits[1].table.as_deref(), Some("Orders"));
        assert_eq!(
            traits[2],
            TableTrait {
                table: None,
                fallback: None
            }
        );
        assert_eq!(traits[2].falls_back(), None);
    }

    #[test]
    fn a_reply_that_does_not_say_is_an_error_not_an_all_clear() {
        for body in [
            r#"{"results":[{"tables":[{"rows":[{"[TableName]":"Sales"}]}]}]}"#,
            r#"{"results":[]}"#,
            r#"{"results":[{"error":{"code":"DaxError","message":"not supported"}}]}"#,
            "oops",
        ] {
            assert!(parse_table_traits(body).is_err(), "{body}");
        }
    }
}
