//! Vector search in Redis: RediSearch indexes with vector fields, and the
//! vector sets of Redis 8. Both answer the keys or members nearest to a
//! vector, or to one that is already stored.

use serde_json::Value;

use super::port::{Cmd, Port, bytes, cmd, integer, number, pairs, scalar, text};
use super::{json, payload};
use crate::tool_read::{ReadError, ToolTable};

/// The most neighbours one search may ask for.
pub const MAX_NEIGHBOURS: usize = 1000;
/// Dimensions accepted from a pasted vector; Redis allows no more.
const MAX_DIMENSIONS: usize = 32_768;
const DISTANCE: &str = "__distance";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Field {
    /// A hash field, or a JSON path.
    pub identifier: String,
    /// The name queries use.
    pub attribute: String,
    pub algorithm: String,
    pub data_type: String,
    pub dimensions: usize,
    pub metric: String,
    /// The index's tuning, under Redis' own names.
    pub tuning: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Index {
    pub name: String,
    pub json: bool,
    pub prefixes: Vec<String>,
    pub documents: Option<i64>,
    /// Documents Redis could not index.
    pub failures: Option<i64>,
    /// Still building.
    pub indexing: bool,
    pub fields: Vec<Field>,
    /// The index could not be read.
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VectorSet {
    pub key: Vec<u8>,
    pub dimensions: Option<usize>,
    pub members: Option<i64>,
    pub quantization: Option<String>,
    /// `VINFO` as it came.
    pub details: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Index {
        index: String,
        json: bool,
        field: Field,
    },
    Set {
        key: Vec<u8>,
        dimensions: Option<usize>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum By {
    Vector(Vec<f64>),
    /// A key of the index, or a member of the set.
    Stored(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub name: Vec<u8>,
    /// Distance for an index (0 is the same), similarity for a set (1 is).
    pub score: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum VectorError {
    NotNumbers,
    Dimensions {
        want: usize,
        got: usize,
    },
    /// A stored type this code does not write.
    DataType(String),
    /// The key is missing or has no vector in that field.
    NoVector,
    Read(ReadError),
}

impl From<ReadError> for VectorError {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

/// The indexes that have a vector field. `None` when the server has no
/// RediSearch.
pub async fn indexes(port: &dyn Port) -> Result<Option<Vec<Index>>, ReadError> {
    let names = match port.read(&[cmd([b"FT._LIST"])]).await {
        Ok(reply) => reply.first().map(names_in).unwrap_or_default(),
        Err(ReadError::Failed(m)) if m.to_ascii_lowercase().contains("unknown command") => {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let mut found = Vec::new();
    for name in names {
        // One at a time: an index dropped meanwhile must not hide the rest.
        match port.read(&[cmd([b"FT.INFO", &name])]).await {
            Ok(reply) => {
                let index = reply
                    .first()
                    .map(|r| index_from(&name, r))
                    .unwrap_or_default();
                if !index.fields.is_empty() {
                    found.push(index);
                }
            }
            Err(ReadError::Failed(message)) => found.push(Index {
                name: String::from_utf8_lossy(&name).into_owned(),
                error: Some(message),
                ..Index::default()
            }),
            Err(e) => return Err(e),
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Some(found))
}

fn names_in(table: &ToolTable) -> Vec<Vec<u8>> {
    let at = table.column(&["index"]).unwrap_or(0);
    table
        .rows
        .iter()
        .filter_map(|row| row.get(at).and_then(bytes))
        .collect()
}

fn index_from(name: &[u8], info: &ToolTable) -> Index {
    let info = pairs(info);
    let get = |wanted: &str| {
        info.iter()
            .find(|(have, _)| have.eq_ignore_ascii_case(wanted.as_bytes()))
            .map(|(_, value)| value)
    };
    let nested = |wanted: &str| -> Value {
        get(wanted)
            .and_then(text)
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null)
    };
    let definition = nested("index_definition");
    let strings = |value: Option<Value>| -> Vec<String> {
        match value {
            Some(Value::Array(list)) => list.iter().filter_map(plain).collect(),
            _ => Vec::new(),
        }
    };
    Index {
        name: String::from_utf8_lossy(name).into_owned(),
        json: entry(&definition, "key_type")
            .and_then(|v| plain(&v))
            .is_some_and(|kind| kind.eq_ignore_ascii_case("json")),
        prefixes: strings(entry(&definition, "prefixes")),
        documents: get("num_docs").and_then(whole),
        failures: get("hash_indexing_failures").and_then(whole),
        indexing: get("indexing").and_then(whole).is_some_and(|n| n != 0),
        fields: match nested("attributes") {
            Value::Array(list) => list.iter().filter_map(field_from).collect(),
            _ => Vec::new(),
        },
        error: None,
    }
}

fn whole(cell: &sqlly_core::CellValue) -> Option<i64> {
    integer(cell).or_else(|| number(cell).map(|n| n as i64))
}

fn plain(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// `name` in a map, or in the flat name-value list older protocols send.
fn entry(value: &Value, name: &str) -> Option<Value> {
    named(value)
        .into_iter()
        .find(|(have, _)| have.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

fn named(value: &Value) -> Vec<(String, Value)> {
    match value {
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        // Flags without a value come last, so pairs stay aligned.
        Value::Array(list) => list
            .as_chunks::<2>()
            .0
            .iter()
            .filter_map(|[name, value]| Some((plain(name)?, value.clone())))
            .collect(),
        _ => Vec::new(),
    }
}

fn field_from(value: &Value) -> Option<Field> {
    let parts = named(value);
    let get = |name: &str| {
        parts
            .iter()
            .find(|(have, _)| have.eq_ignore_ascii_case(name))
            .and_then(|(_, value)| plain(value))
    };
    if !get("type")?.eq_ignore_ascii_case("vector") {
        return None;
    }
    const SHOWN: [&str; 7] = [
        "identifier",
        "attribute",
        "type",
        "algorithm",
        "data_type",
        "dim",
        "distance_metric",
    ];
    Some(Field {
        identifier: get("identifier")?,
        attribute: get("attribute")?,
        algorithm: get("algorithm").unwrap_or_default(),
        data_type: get("data_type").unwrap_or_default(),
        dimensions: get("dim")?.parse().ok()?,
        metric: get("distance_metric").unwrap_or_default(),
        tuning: parts
            .iter()
            .filter(|(name, _)| !SHOWN.iter().any(|s| s.eq_ignore_ascii_case(name)))
            .filter_map(|(name, value)| Some((name.clone(), plain(value)?)))
            .collect(),
    })
}

/// `None` when the key is not a vector set.
pub async fn vector_set(port: &dyn Port, key: &[u8]) -> Result<Option<VectorSet>, ReadError> {
    let kind = port.read(&[cmd([b"TYPE", key])]).await?;
    let kind = kind.first().and_then(scalar).and_then(text);
    if !kind.is_some_and(|k| k.eq_ignore_ascii_case("vectorset")) {
        return Ok(None);
    }
    let reply = port.read(&[cmd([b"VINFO", key])]).await?;
    let info = reply.first().map(pairs).unwrap_or_default();
    let get = |name: &str| {
        info.iter()
            .find(|(have, _)| have == name.as_bytes())
            .map(|(_, value)| value)
    };
    Ok(Some(VectorSet {
        key: key.to_vec(),
        dimensions: get("vector-dim")
            .and_then(whole)
            .and_then(|n| usize::try_from(n).ok()),
        members: get("size").and_then(whole),
        quantization: get("quant-type").and_then(text),
        details: info
            .iter()
            .filter_map(|(name, value)| {
                Some((String::from_utf8_lossy(name).into_owned(), text(value)?))
            })
            .collect(),
    }))
}

/// Numbers from pasted text: a JSON array, or separated by commas or spaces.
pub fn parse_vector(source: &str) -> Result<Vec<f64>, VectorError> {
    let body = source.trim();
    let body = body
        .strip_prefix('[')
        .and_then(|b| b.strip_suffix(']'))
        .unwrap_or(body);
    let mut vector = Vec::new();
    for part in body.split(|c: char| c == ',' || c.is_whitespace()) {
        if part.is_empty() {
            continue;
        }
        let n: f64 = part.parse().map_err(|_| VectorError::NotNumbers)?;
        if !n.is_finite() || vector.len() == MAX_DIMENSIONS {
            return Err(VectorError::NotNumbers);
        }
        vector.push(n);
    }
    if vector.is_empty() {
        return Err(VectorError::NotNumbers);
    }
    Ok(vector)
}

fn width(data_type: &str) -> Option<usize> {
    match data_type.to_ascii_uppercase().as_str() {
        "FLOAT64" => Some(8),
        "FLOAT32" => Some(4),
        "FLOAT16" | "BFLOAT16" => Some(2),
        "INT8" | "UINT8" => Some(1),
        _ => None,
    }
}

/// The bytes Redis expects for a vector of the field's type.
fn encode(field: &Field, vector: &[f64]) -> Result<Vec<u8>, VectorError> {
    match_dimensions(field.dimensions, vector.len())?;
    match field.data_type.to_ascii_uppercase().as_str() {
        "FLOAT32" => vector
            .iter()
            .map(|n| *n as f32)
            // A number past the type's range would become infinite.
            .map(|n| n.is_finite().then_some(n.to_le_bytes()))
            .collect::<Option<Vec<_>>>()
            .map(|parts| parts.concat())
            .ok_or(VectorError::NotNumbers),
        "FLOAT64" => Ok(vector.iter().flat_map(|n| n.to_le_bytes()).collect()),
        _ => Err(VectorError::DataType(field.data_type.clone())),
    }
}

fn match_dimensions(want: usize, got: usize) -> Result<(), VectorError> {
    if want == got {
        Ok(())
    } else {
        Err(VectorError::Dimensions { want, got })
    }
}

/// A field name inside a query, where punctuation has a meaning.
fn escaped(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if !c.is_alphanumeric() && c != '_' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The command for a search. For an index and a stored key this reads the
/// key's vector first, since `FT.SEARCH` takes only the vector itself.
pub async fn search_command(
    port: &dyn Port,
    target: &Target,
    by: &By,
    neighbours: usize,
    filter: &str,
) -> Result<Cmd, VectorError> {
    let wanted = neighbours.clamp(1, MAX_NEIGHBOURS).to_string();
    let filter = filter.trim();
    match target {
        Target::Index { json, field, index } => {
            let blob = match by {
                By::Vector(vector) => encode(field, vector)?,
                By::Stored(key) => stored(port, *json, field, key).await?,
            };
            let base = if filter.is_empty() || filter == "*" {
                "*".to_string()
            } else {
                format!("({filter})")
            };
            let query = format!(
                "{base}=>[KNN {wanted} @{} $BLOB AS {DISTANCE}]",
                escaped(&field.attribute)
            );
            Ok(cmd([
                b"FT.SEARCH",
                index.as_bytes(),
                query.as_bytes(),
                b"PARAMS",
                b"2",
                b"BLOB",
                &blob,
                b"SORTBY",
                DISTANCE.as_bytes(),
                b"RETURN",
                b"1",
                DISTANCE.as_bytes(),
                b"LIMIT",
                b"0",
                wanted.as_bytes(),
                b"DIALECT",
                b"2",
            ]))
        }
        Target::Set { key, dimensions } => {
            let mut command = cmd([b"VSIM", key]);
            match by {
                By::Stored(member) => command.extend([b"ELE".to_vec(), member.clone()]),
                By::Vector(vector) => {
                    if let Some(want) = dimensions {
                        match_dimensions(*want, vector.len())?;
                    }
                    command.push(b"VALUES".to_vec());
                    command.push(vector.len().to_string().into_bytes());
                    command.extend(vector.iter().map(|n| n.to_string().into_bytes()));
                }
            }
            command.extend([
                b"WITHSCORES".to_vec(),
                b"COUNT".to_vec(),
                wanted.into_bytes(),
            ]);
            if !filter.is_empty() {
                command.extend([b"FILTER".to_vec(), filter.as_bytes().to_vec()]);
            }
            Ok(command)
        }
    }
}

async fn stored(
    port: &dyn Port,
    is_json: bool,
    field: &Field,
    key: &[u8],
) -> Result<Vec<u8>, VectorError> {
    let path = field.identifier.as_bytes();
    if is_json {
        let reply = port.read(&[cmd([b"JSON.GET", key, path])]).await?;
        let source = reply
            .first()
            .and_then(scalar)
            .and_then(text)
            .filter(|t| t.len() <= payload::MAX_BYTES && json::is_valid(t))
            .ok_or(VectorError::NoVector)?;
        let value: Value = serde_json::from_str(&source).map_err(|_| VectorError::NoVector)?;
        return encode(field, &first_vector(&value).ok_or(VectorError::NoVector)?);
    }
    let reply = port.read(&[cmd([b"HGET", key, path])]).await?;
    let blob = reply
        .first()
        .and_then(scalar)
        .and_then(bytes)
        .ok_or(VectorError::NoVector)?;
    let width =
        width(&field.data_type).ok_or_else(|| VectorError::DataType(field.data_type.clone()))?;
    if blob.len() != field.dimensions * width {
        return Err(VectorError::Dimensions {
            want: field.dimensions,
            got: blob.len() / width,
        });
    }
    Ok(blob)
}

/// A JSON path answers a list of matches, each of them a vector.
fn first_vector(value: &Value) -> Option<Vec<f64>> {
    let list = value.as_array()?;
    match list.first()? {
        inner @ Value::Array(_) => first_vector(inner),
        _ => list.iter().map(Value::as_f64).collect(),
    }
}

pub async fn search(
    port: &dyn Port,
    target: &Target,
    by: &By,
    neighbours: usize,
    filter: &str,
) -> Result<Vec<Hit>, VectorError> {
    let command = search_command(port, target, by, neighbours, filter).await?;
    let reply = port.read(&[command]).await?;
    let Some(table) = reply.first() else {
        return Ok(Vec::new());
    };
    Ok(match target {
        Target::Index { .. } => {
            let score = table.column(&[DISTANCE]);
            table
                .rows
                .iter()
                // No hits come back as one row with a null key.
                .filter_map(|row| {
                    Some(Hit {
                        name: bytes(row.first()?)?,
                        score: score.and_then(|at| row.get(at)).and_then(number),
                    })
                })
                .collect()
        }
        Target::Set { .. } => pairs(table)
            .into_iter()
            .map(|(name, score)| Hit {
                name,
                score: number(&score),
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use sqlly_core::CellValue;

    use super::super::port::fake::{FakePort, list, one, s, table, two};
    use super::super::port::script;
    use super::*;

    const ATTRIBUTES: &str = r#"[["identifier","title","attribute","title","type","TEXT","WEIGHT","1"],["identifier","$.vec","attribute","v-1","type","VECTOR","algorithm","HNSW","data_type","FLOAT32","dim",2,"distance_metric","COSINE","M",16]]"#;

    fn field(data_type: &str) -> Field {
        Field {
            identifier: "vec".into(),
            attribute: "v-1".into(),
            data_type: data_type.into(),
            dimensions: 2,
            ..Field::default()
        }
    }

    fn index(json: bool, data_type: &str) -> Target {
        Target::Index {
            index: "idx".into(),
            json,
            field: field(data_type),
        }
    }

    #[tokio::test]
    async fn an_index_is_read_in_either_protocol() {
        let maps = r#"[{"identifier":"$.vec","attribute":"v-1","type":"VECTOR","algorithm":"HNSW","data_type":"FLOAT32","dim":2,"distance_metric":"COSINE","M":16,"flags":[]}]"#;
        for attributes in [ATTRIBUTES, maps] {
            let port = FakePort::default()
                .on("FT._LIST", table(&["index"], vec![vec![s("idx")]]))
                .on(
                    "FT.INFO idx",
                    two(
                        ["field", "value"],
                        vec![
                            (
                                s("index_definition"),
                                s(r#"["key_type","JSON","prefixes",["doc:"]]"#),
                            ),
                            (s("attributes"), s(attributes)),
                            (s("num_docs"), s("12")),
                        ],
                    ),
                );
            let found = indexes(&port).await.unwrap().unwrap();
            assert_eq!(found.len(), 1);
            assert!(found[0].json);
            assert_eq!(found[0].prefixes, ["doc:"]);
            assert_eq!(found[0].documents, Some(12));
            let field = &found[0].fields[0];
            assert_eq!((field.dimensions, field.metric.as_str()), (2, "COSINE"));
            assert_eq!(field.tuning, [("M".to_string(), "16".to_string())]);
        }
    }

    #[test]
    fn pasted_vectors_are_checked() {
        assert_eq!(parse_vector("[1, -2.5e1]"), Ok(vec![1.0, -25.0]));
        assert_eq!(parse_vector("1 2\n3"), Ok(vec![1.0, 2.0, 3.0]));
        for bad in ["", "[]", "1,x", "NaN", "inf", "[1"] {
            assert_eq!(parse_vector(bad), Err(VectorError::NotNumbers), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_vector_of_the_wrong_shape_is_never_sent() {
        let port = FakePort::default();
        let by = By::Vector(vec![1.0]);
        assert_eq!(
            search(&port, &index(false, "FLOAT32"), &by, 5, "").await,
            Err(VectorError::Dimensions { want: 2, got: 1 })
        );
        let by = By::Vector(vec![1.0, 2.0]);
        assert_eq!(
            search(&port, &index(false, "INT8"), &by, 5, "").await,
            Err(VectorError::DataType("INT8".into()))
        );
        let by = By::Vector(vec![1e300, 2.0]);
        assert_eq!(
            search(&port, &index(false, "FLOAT32"), &by, 5, "").await,
            Err(VectorError::NotNumbers)
        );
        assert!(port.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_search_carries_the_bytes_of_the_vector() {
        let port = FakePort::default();
        let command = search_command(
            &port,
            &index(false, "FLOAT32"),
            &By::Vector(vec![1.0, 2.0]),
            5,
            "@year:[2020 2024]",
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&command[2]),
            "(@year:[2020 2024])=>[KNN 5 @v\\-1 $BLOB AS __distance]"
        );
        assert_eq!(command[6], [0, 0, 128, 63, 0, 0, 0, 64]);
        assert_eq!(script(&[command]).lines().count(), 1);
    }

    #[tokio::test]
    async fn a_stored_vector_is_looked_up_first() {
        let port = FakePort::default()
            .on(
                "HGET doc:1 vec",
                one(CellValue::Bytes(vec![0, 0, 128, 63, 0, 0, 0, 192])),
            )
            .on("JSON.GET doc:1 vec", one(s("[[1,-2]]")));
        let by = By::Stored(b"doc:1".to_vec());
        let hash = search_command(&port, &index(false, "FLOAT32"), &by, 1, "").await;
        let json = search_command(&port, &index(true, "FLOAT32"), &by, 1, "").await;
        assert_eq!(hash.unwrap()[6], json.unwrap()[6]);
        let missing = By::Stored(b"doc:2".to_vec());
        assert_eq!(
            search_command(&port, &index(false, "FLOAT32"), &missing, 1, "").await,
            Err(VectorError::NoVector)
        );
    }

    #[tokio::test]
    async fn a_vector_set_answers_members_with_their_similarity() {
        let port = FakePort::default().on(
            "VSIM vec ELE a WITHSCORES COUNT 2",
            list(vec![s("a"), s("1"), s("b"), s("0.75")]),
        );
        let target = Target::Set {
            key: b"vec".to_vec(),
            dimensions: Some(2),
        };
        let hits = search(&port, &target, &By::Stored(b"a".to_vec()), 2, "")
            .await
            .unwrap();
        assert_eq!(
            hits[1],
            Hit {
                name: b"b".to_vec(),
                score: Some(0.75)
            }
        );
    }
}
