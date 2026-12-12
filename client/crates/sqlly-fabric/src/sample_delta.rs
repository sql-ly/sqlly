//! Synthetic Delta logs for the sample tenant's lakehouses, and the
//! [`LogBuilder`] the tests use to write them. Real protocol files (JSON
//! commits, Parquet checkpoints) in memory, so the sample exercises the same
//! replay as live data: a clean table, a small-file-heavy one, a
//! never-optimized one, a partly read one, a refused V2 checkpoint and a
//! folder this identity cannot list.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use parquet::basic::Compression;
use parquet::data_type::{BoolType, ByteArray, ByteArrayType, Int32Type, Int64Type};
use parquet::file::properties::WriterProperties;
use parquet::file::writer::{SerializedFileWriter, SerializedRowGroupWriter};
use parquet::schema::parser::parse_message_type;

use crate::delta_log::{MemoryLogStore, version_name};
use crate::model::ResourceKey;

const MB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointFile {
    Single,
    Parts(u32),
}

#[derive(Clone, Debug)]
struct Live {
    size: u64,
    dv_cardinality: Option<i64>,
}

/// Writes a table's `_delta_log` into a [`MemoryLogStore`].
pub struct LogBuilder {
    log_dir: String,
    clock: DateTime<Utc>,
    next: u64,
    store: MemoryLogStore,
    live: BTreeMap<String, Live>,
    schema_string: String,
    partitions: Vec<String>,
    config: Vec<(String, String)>,
    protocol: (i32, i32, Vec<String>, Vec<String>),
}

fn schema_json(cols: &[(&str, &str)]) -> String {
    let fields: Vec<serde_json::Value> = cols
        .iter()
        .map(|(n, t)| serde_json::json!({"name": n, "type": t, "nullable": true, "metadata": {}}))
        .collect();
    serde_json::json!({"type": "struct", "fields": fields}).to_string()
}

impl LogBuilder {
    /// `table_dir` is `Tables/{table}` or `Tables/{schema}/{table}`.
    pub fn new(table_dir: &str, start: DateTime<Utc>) -> Self {
        Self {
            log_dir: format!("{}/_delta_log", table_dir.trim_matches('/')),
            clock: start,
            next: 0,
            store: MemoryLogStore::new(),
            live: BTreeMap::new(),
            schema_string: String::new(),
            partitions: Vec::new(),
            config: Vec::new(),
            protocol: (1, 2, Vec::new(), Vec::new()),
        }
    }

    /// The time of the next commit; later commits follow a minute apart.
    pub fn at(&mut self, t: DateTime<Utc>) -> &mut Self {
        self.clock = t;
        self
    }

    /// The version the next commit gets.
    pub fn next_version(&self) -> u64 {
        self.next
    }

    fn commit(&mut self, lines: Vec<serde_json::Value>) {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let name = format!("{}.json", version_name(self.next));
        self.store.put(
            &format!("{}/{name}", self.log_dir),
            text.into_bytes(),
            Some(self.clock),
        );
        self.next += 1;
        self.clock += Duration::minutes(1);
    }

    fn info(&self, op: &str, params: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"commitInfo": {
            "timestamp": self.clock.timestamp_millis(),
            "operation": op,
            "operationParameters": params,
            "engineInfo": "Apache-Spark/3.5.1 Delta-Lake/3.2.0"
        }})
    }

    fn protocol_line(&self) -> serde_json::Value {
        let (r, w, rf, wf) = &self.protocol;
        let mut p = serde_json::json!({"minReaderVersion": r, "minWriterVersion": w});
        if *r >= 3 {
            p["readerFeatures"] = serde_json::json!(rf);
        }
        if *w >= 7 {
            p["writerFeatures"] = serde_json::json!(wf);
        }
        serde_json::json!({ "protocol": p })
    }

    fn metadata_line(&self) -> serde_json::Value {
        let config: serde_json::Map<String, serde_json::Value> = self
            .config
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        serde_json::json!({"metaData": {
            "id": "00000000-0000-4000-8000-000000000001",
            "format": {"provider": "parquet", "options": {}},
            "schemaString": self.schema_string,
            "partitionColumns": self.partitions,
            "configuration": config,
            "createdTime": self.clock.timestamp_millis()
        }})
    }

    /// Version 0: CREATE TABLE with the protocol `(reader, writer,
    /// readerFeatures, writerFeatures)`.
    pub fn create(
        &mut self,
        cols: &[(&str, &str)],
        partitions: &[&str],
        config: &[(&str, &str)],
        protocol: (i32, i32, &[&str], &[&str]),
    ) -> &mut Self {
        self.schema_string = schema_json(cols);
        self.partitions = partitions.iter().map(|s| s.to_string()).collect();
        self.config = config
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let owned = |f: &[&str]| f.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        self.protocol = (protocol.0, protocol.1, owned(protocol.2), owned(protocol.3));
        let lines = vec![
            self.info("CREATE TABLE", serde_json::json!({"isManaged": "true"})),
            self.protocol_line(),
            self.metadata_line(),
        ];
        self.commit(lines);
        self
    }

    /// Version 0 with a raw `schemaString` (column mapping tests).
    pub fn create_with_schema(
        &mut self,
        schema_string: &str,
        config: &[(&str, &str)],
    ) -> &mut Self {
        self.schema_string = schema_string.to_string();
        self.config = config
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        self.protocol = (2, 5, Vec::new(), Vec::new());
        let lines = vec![
            self.info("CREATE TABLE", serde_json::json!({})),
            self.protocol_line(),
            self.metadata_line(),
        ];
        self.commit(lines);
        self
    }

    /// One commit with `operation`, adding `(path, bytes)` files and
    /// removing `removes`.
    pub fn write(&mut self, op: &str, adds: &[(&str, u64)], removes: &[&str]) -> &mut Self {
        let params = match op {
            "OPTIMIZE" => serde_json::json!({"predicate": "[]", "zOrderBy": "[]", "auto": "false"}),
            "MERGE" => serde_json::json!({"predicate": "[\"(t.Id = s.Id)\"]"}),
            "WRITE" | "STREAMING UPDATE" => serde_json::json!({"mode": "Append"}),
            _ => serde_json::json!({}),
        };
        let mut lines = vec![self.info(op, params)];
        let ts = self.clock.timestamp_millis();
        let data_change = op != "OPTIMIZE";
        for path in removes {
            let dv = self.live.remove(*path).and_then(|l| l.dv_cardinality);
            let mut r = serde_json::json!({"path": path, "deletionTimestamp": ts, "dataChange": data_change});
            if let Some(card) = dv {
                r["deletionVector"] = dv_json(path, card);
            }
            lines.push(serde_json::json!({ "remove": r }));
        }
        for (path, size) in adds {
            self.live.insert(
                path.to_string(),
                Live {
                    size: *size,
                    dv_cardinality: None,
                },
            );
            lines.push(serde_json::json!({"add": {
                "path": path, "partitionValues": {}, "size": size,
                "modificationTime": ts, "dataChange": data_change,
                "stats": "{\"numRecords\":1000}"
            }}));
        }
        self.commit(lines);
        self
    }

    /// A DELETE that marks rows in `path` with a deletion vector instead of
    /// rewriting the file.
    pub fn delete_with_dv(&mut self, path: &str, rows: i64) -> &mut Self {
        let Some(old) = self.live.get(path).cloned() else {
            return self;
        };
        let ts = self.clock.timestamp_millis();
        let mut lines = vec![self.info(
            "DELETE",
            serde_json::json!({"predicate": "[\"(Status = 'cancelled')\"]"}),
        )];
        let mut remove =
            serde_json::json!({"path": path, "deletionTimestamp": ts, "dataChange": true});
        if let Some(card) = old.dv_cardinality {
            remove["deletionVector"] = dv_json(path, card);
        }
        lines.push(serde_json::json!({ "remove": remove }));
        let card = old.dv_cardinality.unwrap_or(0) + rows;
        lines.push(serde_json::json!({"add": {
            "path": path, "partitionValues": {}, "size": old.size,
            "modificationTime": ts, "dataChange": true,
            "deletionVector": dv_json(path, card)
        }}));
        self.live.insert(
            path.to_string(),
            Live {
                size: old.size,
                dv_cardinality: Some(card),
            },
        );
        self.commit(lines);
        self
    }

    /// VACUUM START and VACUUM END commits (vacuum logging on).
    pub fn vacuum(&mut self) -> &mut Self {
        let start = self.info(
            "VACUUM START",
            serde_json::json!({"retentionCheckEnabled": true, "defaultRetentionMillis": 604_800_000}),
        );
        self.commit(vec![start]);
        let end = self.info("VACUUM END", serde_json::json!({"status": "COMPLETED"}));
        self.commit(vec![end]);
        self
    }

    /// A checkpoint of the state after the last commit.
    ///
    /// # Panics
    ///
    /// When the checkpoint cannot be written. Its schema and values are
    /// fixed, so that is a defect in this builder, and a silent empty file
    /// would only show up later as a reader that cannot explain itself. Use
    /// [`Self::try_checkpoint`] to handle the error instead.
    pub fn checkpoint(&mut self, kind: CheckpointFile) -> &mut Self {
        if let Err(e) = self.try_checkpoint(kind) {
            panic!("checkpoint in {} was not written: {e}", self.log_dir);
        }
        self
    }

    /// [`Self::checkpoint`], returning the Parquet writer's error. Nothing
    /// is stored unless every part was written.
    pub fn try_checkpoint(&mut self, kind: CheckpointFile) -> parquet::errors::Result<&mut Self> {
        let version = self.next.saturating_sub(1);
        let parts = match kind {
            CheckpointFile::Single => 1,
            CheckpointFile::Parts(p) => p.max(1),
        };
        let adds: Vec<(&String, &Live)> = self.live.iter().collect();
        let per_part = adds.len().div_ceil(parts as usize).max(1);
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for p in 0..parts {
            let chunk: Vec<(&String, &Live)> = adds
                .iter()
                .skip(p as usize * per_part)
                .take(per_part)
                .copied()
                .collect();
            let bytes = self.checkpoint_parquet(p == 0, &chunk)?;
            let name = match kind {
                CheckpointFile::Single => format!("{}.checkpoint.parquet", version_name(version)),
                CheckpointFile::Parts(n) => format!(
                    "{}.checkpoint.{:010}.{:010}.parquet",
                    version_name(version),
                    p + 1,
                    n
                ),
            };
            files.push((name, bytes));
        }
        let last = serde_json::json!({"version": version, "size": adds.len() + 2});
        for (name, bytes) in files {
            self.store
                .put(&format!("{}/{name}", self.log_dir), bytes, Some(self.clock));
        }
        self.store.put(
            &format!("{}/_last_checkpoint", self.log_dir),
            last.to_string().into_bytes(),
            Some(self.clock),
        );
        Ok(self)
    }

    /// Any file in `_delta_log` by name.
    pub fn put_raw(&mut self, name: &str, bytes: &[u8]) -> &mut Self {
        self.store.put(
            &format!("{}/{name}", self.log_dir),
            bytes.to_vec(),
            Some(self.clock),
        );
        if let Some(v) = name
            .strip_suffix(".json")
            .and_then(|h| h.parse::<u64>().ok())
        {
            self.next = self.next.max(v + 1);
        }
        self
    }

    /// Deletes a `_delta_log` file, as log cleanup does with old commits.
    pub fn remove_raw(&mut self, name: &str) -> &mut Self {
        self.store.remove(&format!("{}/{name}", self.log_dir));
        self
    }

    pub fn store(&self) -> MemoryLogStore {
        self.store.clone()
    }

    /// Copies this table's files into `into`.
    pub fn merge_into(&self, into: &mut MemoryLogStore) {
        into.extend(&self.store);
    }

    fn checkpoint_parquet(
        &self,
        with_meta: bool,
        adds: &[(&String, &Live)],
    ) -> parquet::errors::Result<Vec<u8>> {
        write_checkpoint(
            CHECKPOINT_SCHEMA,
            with_meta.then_some(&self.protocol),
            with_meta.then_some({
                (
                    self.schema_string.as_str(),
                    self.partitions.as_slice(),
                    self.config.as_slice(),
                )
            }),
            adds,
        )
    }
}

fn dv_json(path: &str, cardinality: i64) -> serde_json::Value {
    serde_json::json!({
        "storageType": "u",
        "pathOrInlineDv": format!("dv{:0>18}", path.len()),
        "offset": 1,
        "sizeInBytes": 36,
        "cardinality": cardinality
    })
}

const CHECKPOINT_SCHEMA: &str = "
message spark_schema {
  optional group protocol {
    optional int32 minReaderVersion;
    optional int32 minWriterVersion;
    optional group readerFeatures (LIST) { repeated group list { optional binary element (UTF8); } }
    optional group writerFeatures (LIST) { repeated group list { optional binary element (UTF8); } }
  }
  optional group metaData {
    optional binary id (UTF8);
    optional binary schemaString (UTF8);
    optional group partitionColumns (LIST) { repeated group list { optional binary element (UTF8); } }
    optional group configuration (MAP) {
      repeated group key_value { required binary key (UTF8); optional binary value (UTF8); }
    }
  }
  optional group add {
    optional binary path (UTF8);
    optional int64 size;
    optional int64 modificationTime;
    optional boolean dataChange;
    optional binary stats (UTF8);
    optional group deletionVector {
      optional binary storageType (UTF8);
      optional binary pathOrInlineDv (UTF8);
      optional int32 offset;
      optional int32 sizeInBytes;
      optional int64 cardinality;
    }
  }
  optional group remove {
    optional binary path (UTF8);
  }
}";

/// Which action a checkpoint row holds.
enum CpRow<'a> {
    Protocol(&'a (i32, i32, Vec<String>, Vec<String>)),
    Meta(&'a str, &'a [String], &'a [(String, String)]),
    Add(&'a str, &'a Live),
}

/// One leaf value: `(definition level, repetition level, value)`.
type Cell<T> = (i16, i16, Option<T>);

fn list_cells<T: Clone>(present: bool, parent_def: i16, items: &[T]) -> Vec<Cell<T>> {
    if !present {
        return vec![(0, 0, None)];
    }
    if items.is_empty() {
        return vec![(parent_def + 1, 0, None)];
    }
    items
        .iter()
        .enumerate()
        .map(|(i, v)| (parent_def + 3, i16::from(i > 0), Some(v.clone())))
        .collect()
}

type ColumnWriteResult = parquet::errors::Result<()>;

/// The next leaf column of the checkpoint schema. Running out means the
/// schema and the writes below disagree, which is an error, not a file with
/// columns missing.
fn next_column<'a>(
    rg: &'a mut SerializedRowGroupWriter<'_, Vec<u8>>,
) -> parquet::errors::Result<parquet::file::writer::SerializedColumnWriter<'a>> {
    rg.next_column()?.ok_or_else(|| {
        parquet::errors::ParquetError::General(
            "the checkpoint schema has fewer columns than the checkpoint writes".to_string(),
        )
    })
}

fn put_bytes(
    rg: &mut SerializedRowGroupWriter<'_, Vec<u8>>,
    cells: Vec<Cell<String>>,
    repeated: bool,
) -> ColumnWriteResult {
    let mut col = next_column(rg)?;
    let values: Vec<ByteArray> = cells
        .iter()
        .filter_map(|c| c.2.as_deref().map(ByteArray::from))
        .collect();
    let defs: Vec<i16> = cells.iter().map(|c| c.0).collect();
    let reps: Vec<i16> = cells.iter().map(|c| c.1).collect();
    col.typed::<ByteArrayType>().write_batch(
        &values,
        Some(&defs),
        repeated.then_some(reps.as_slice()),
    )?;
    col.close()
}

fn put_i64(
    rg: &mut SerializedRowGroupWriter<'_, Vec<u8>>,
    cells: Vec<Cell<i64>>,
) -> ColumnWriteResult {
    let mut col = next_column(rg)?;
    let values: Vec<i64> = cells.iter().filter_map(|c| c.2).collect();
    let defs: Vec<i16> = cells.iter().map(|c| c.0).collect();
    col.typed::<Int64Type>()
        .write_batch(&values, Some(&defs), None)?;
    col.close()
}

fn put_i32(
    rg: &mut SerializedRowGroupWriter<'_, Vec<u8>>,
    cells: Vec<Cell<i32>>,
) -> ColumnWriteResult {
    let mut col = next_column(rg)?;
    let values: Vec<i32> = cells.iter().filter_map(|c| c.2).collect();
    let defs: Vec<i16> = cells.iter().map(|c| c.0).collect();
    col.typed::<Int32Type>()
        .write_batch(&values, Some(&defs), None)?;
    col.close()
}

fn put_bool(
    rg: &mut SerializedRowGroupWriter<'_, Vec<u8>>,
    cells: Vec<Cell<bool>>,
) -> ColumnWriteResult {
    let mut col = next_column(rg)?;
    let values: Vec<bool> = cells.iter().filter_map(|c| c.2).collect();
    let defs: Vec<i16> = cells.iter().map(|c| c.0).collect();
    col.typed::<BoolType>()
        .write_batch(&values, Some(&defs), None)?;
    col.close()
}

/// The schema string, partition columns and configuration of a
/// checkpoint's metaData action.
type MetaParts<'a> = (&'a str, &'a [String], &'a [(String, String)]);

/// A Snappy-compressed classic checkpoint part, laid out as Spark writes
/// them (one nullable struct column per action). `schema` is
/// [`CHECKPOINT_SCHEMA`]; the columns below are written in its order.
fn write_checkpoint(
    schema: &str,
    protocol: Option<&(i32, i32, Vec<String>, Vec<String>)>,
    meta: Option<MetaParts<'_>>,
    adds: &[(&String, &Live)],
) -> parquet::errors::Result<Vec<u8>> {
    let mut rows: Vec<CpRow<'_>> = Vec::new();
    if let Some(p) = protocol {
        rows.push(CpRow::Protocol(p));
    }
    if let Some((s, parts, conf)) = meta {
        rows.push(CpRow::Meta(s, parts, conf));
    }
    rows.extend(adds.iter().map(|(p, l)| CpRow::Add(p.as_str(), l)));

    let schema = Arc::new(parse_message_type(schema)?);
    let props = Arc::new(
        WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .build(),
    );
    let mut writer = SerializedFileWriter::new(Vec::new(), schema, props)?;
    let mut rg = writer.next_row_group()?;

    // Scalar leaf two levels down (`action.field`).
    let scalar = |pick: &dyn Fn(&CpRow<'_>) -> Option<Option<String>>| -> Vec<Cell<String>> {
        rows.iter()
            .map(|r| match pick(r) {
                Some(Some(v)) => (2, 0, Some(v)),
                Some(None) => (1, 0, None),
                None => (0, 0, None),
            })
            .collect()
    };
    let protocol_list = |which: usize| -> Vec<Cell<String>> {
        rows.iter()
            .flat_map(|r| match r {
                CpRow::Protocol(p) => {
                    let (present, items) = if which == 0 {
                        (p.0 >= 3, &p.2)
                    } else {
                        (p.1 >= 7, &p.3)
                    };
                    if present {
                        list_cells(true, 1, items)
                    } else {
                        vec![(1, 0, None)]
                    }
                }
                _ => list_cells(false, 1, &Vec::<String>::new()),
            })
            .collect()
    };
    let int_of = |r: &CpRow<'_>, which: usize| match r {
        CpRow::Protocol(p) => (2, 0, Some(if which == 0 { p.0 } else { p.1 })),
        _ => (0, 0, None),
    };

    // protocol
    put_i32(&mut rg, rows.iter().map(|r| int_of(r, 0)).collect())?;
    put_i32(&mut rg, rows.iter().map(|r| int_of(r, 1)).collect())?;
    put_bytes(&mut rg, protocol_list(0), true)?;
    put_bytes(&mut rg, protocol_list(1), true)?;
    // metaData
    put_bytes(
        &mut rg,
        scalar(&|r| match r {
            CpRow::Meta(..) => Some(Some("00000000-0000-4000-8000-000000000001".into())),
            _ => None,
        }),
        false,
    )?;
    put_bytes(
        &mut rg,
        scalar(&|r| match r {
            CpRow::Meta(s, ..) => Some(Some(s.to_string())),
            _ => None,
        }),
        false,
    )?;
    put_bytes(
        &mut rg,
        rows.iter()
            .flat_map(|r| match r {
                CpRow::Meta(_, parts, _) => list_cells(true, 1, parts),
                _ => list_cells(false, 1, &Vec::<String>::new()),
            })
            .collect(),
        true,
    )?;
    let map_cells = |value: bool| -> Vec<Cell<String>> {
        rows.iter()
            .flat_map(|r| match r {
                CpRow::Meta(_, _, []) => vec![(2, 0, None)],
                CpRow::Meta(_, _, conf) => conf
                    .iter()
                    .enumerate()
                    .map(|(i, (k, v))| {
                        let def = if value { 4 } else { 3 };
                        (
                            def,
                            i16::from(i > 0),
                            Some(if value { v } else { k }.clone()),
                        )
                    })
                    .collect(),
                _ => vec![(0, 0, None)],
            })
            .collect()
    };
    put_bytes(&mut rg, map_cells(false), true)?;
    put_bytes(&mut rg, map_cells(true), true)?;
    // add
    let add_i64 = |pick: &dyn Fn(&Live) -> i64| -> Vec<Cell<i64>> {
        rows.iter()
            .map(|r| match r {
                CpRow::Add(_, l) => (2, 0, Some(pick(l))),
                _ => (0, 0, None),
            })
            .collect()
    };
    put_bytes(
        &mut rg,
        scalar(&|r| match r {
            CpRow::Add(p, _) => Some(Some(p.to_string())),
            _ => None,
        }),
        false,
    )?;
    put_i64(&mut rg, add_i64(&|l| l.size as i64))?;
    put_i64(&mut rg, add_i64(&|_| 1_765_353_600_000))?;
    put_bool(
        &mut rg,
        rows.iter()
            .map(|r| match r {
                CpRow::Add(..) => (2, 0, Some(false)),
                _ => (0, 0, None),
            })
            .collect(),
    )?;
    put_bytes(
        &mut rg,
        scalar(&|r| match r {
            CpRow::Add(..) => Some(Some("{\"numRecords\":1000}".into())),
            _ => None,
        }),
        false,
    )?;
    // add.deletionVector: three levels down.
    let dv_cells = |pick: &dyn Fn(&str, i64) -> String| -> Vec<Cell<String>> {
        rows.iter()
            .map(|r| match r {
                CpRow::Add(p, l) => match l.dv_cardinality {
                    Some(c) => (3, 0, Some(pick(p, c))),
                    None => (1, 0, None),
                },
                _ => (0, 0, None),
            })
            .collect()
    };
    let dv_num = |pick: &dyn Fn(i64) -> i64| -> Vec<Cell<i64>> {
        rows.iter()
            .map(|r| match r {
                CpRow::Add(_, l) => match l.dv_cardinality {
                    Some(c) => (3, 0, Some(pick(c))),
                    None => (1, 0, None),
                },
                _ => (0, 0, None),
            })
            .collect()
    };
    put_bytes(&mut rg, dv_cells(&|_, _| "u".into()), false)?;
    put_bytes(
        &mut rg,
        dv_cells(&|p, _| format!("dv{:0>18}", p.len())),
        false,
    )?;
    put_i32(
        &mut rg,
        dv_num(&|_| 1)
            .into_iter()
            .map(|(d, r, v)| (d, r, v.map(|x| x as i32)))
            .collect(),
    )?;
    put_i32(
        &mut rg,
        dv_num(&|_| 36)
            .into_iter()
            .map(|(d, r, v)| (d, r, v.map(|x| x as i32)))
            .collect(),
    )?;
    put_i64(&mut rg, dv_num(&|c| c))?;
    // remove (never in these checkpoints)
    put_bytes(&mut rg, rows.iter().map(|_| (0, 0, None)).collect(), false)?;
    rg.close()?;
    writer.into_inner()
}

// ---- the sample tenant's lakehouses ------------------------------------------

/// Each sample lakehouse's OneLake files (only `_delta_log` folders).
pub fn sample_lakehouse_logs(
    now: DateTime<Utc>,
    gold: ResourceKey,
    silver: ResourceKey,
    bronze: ResourceKey,
) -> Vec<(ResourceKey, MemoryLogStore)> {
    vec![
        (gold, gold_lakehouse(now)),
        (silver, silver_lakehouse(now)),
        (bronze, bronze_lakehouse(now)),
    ]
}

/// `daily_revenue` is healthy: large compacted files, OPTIMIZE and VACUUM
/// recently, V-Order on, a checkpoint. `orders` is small-file-heavy: a
/// streaming append every few minutes since its last OPTIMIZE.
pub(crate) fn gold_lakehouse(now: DateTime<Utc>) -> MemoryLogStore {
    let mut store = MemoryLogStore::new();

    let mut daily = LogBuilder::new("Tables/daily_revenue", now - Duration::days(60));
    daily.create(
        &[
            ("Day", "date"),
            ("Region", "string"),
            ("Revenue", "decimal(18,2)"),
        ],
        &[],
        &[("delta.parquet.vorder.enabled", "true")],
        (1, 2, &[], &[]),
    );
    let mut names: Vec<String> = Vec::new();
    for i in 0..48 {
        daily.at(now - Duration::days(50) + Duration::hours(i * 20));
        let name = format!("part-{i:05}-a1.snappy.parquet");
        daily.write("WRITE", &[(&name, 9 * MB)], &[]);
        names.push(name);
    }
    daily.checkpoint(CheckpointFile::Single);
    daily.at(now - Duration::days(2));
    let compacted: Vec<(String, u64)> = (0..4)
        .map(|i| (format!("part-{i:05}-opt.snappy.parquet"), 220 * MB + i * MB))
        .collect();
    let adds: Vec<(&str, u64)> = compacted.iter().map(|(n, s)| (n.as_str(), *s)).collect();
    let removes: Vec<&str> = names.iter().map(String::as_str).collect();
    daily.write("OPTIMIZE", &adds, &removes);
    daily.at(now - Duration::days(1));
    daily.vacuum();
    daily.at(now - Duration::hours(2));
    daily.write("WRITE", &[("part-00000-b7.snappy.parquet", 180 * MB)], &[]);
    daily.merge_into(&mut store);

    let mut orders = LogBuilder::new("Tables/orders", now - Duration::days(40));
    orders.create(
        &[
            ("OrderId", "long"),
            ("CustomerId", "long"),
            ("Total", "decimal(18,2)"),
            ("Region", "string"),
            ("Tags", "array<string>"),
            ("OrderTs", "timestamp"),
        ],
        &[],
        &[],
        (1, 2, &[], &[]),
    );
    orders.at(now - Duration::days(30));
    orders.write(
        "WRITE",
        &[("part-00000-base.snappy.parquet", 256 * MB)],
        &[],
    );
    orders.at(now - Duration::days(21));
    orders.write("OPTIMIZE", &[], &[]);
    // Streaming appends of about 1.5 MB each, every few hours.
    let mut v = orders.next_version();
    while v < 120 {
        orders.at(now - Duration::days(20) + Duration::minutes((v as i64) * 230));
        orders.write(
            "STREAMING UPDATE",
            &[(
                &format!("part-{v:05}-s.snappy.parquet"),
                MB + (v % 7) * 100_000,
            )],
            &[],
        );
        v = orders.next_version();
    }
    orders.checkpoint(CheckpointFile::Parts(2));
    while orders.next_version() < 124 {
        let v = orders.next_version();
        orders.at(now - Duration::minutes(20 + (124 - v as i64) * 7));
        orders.write(
            "STREAMING UPDATE",
            &[(&format!("part-{v:05}-s.snappy.parquet"), 900_000)],
            &[],
        );
    }
    // The last commit adds Region, 20 minutes ago.
    orders.at(now - Duration::minutes(20));
    orders.write(
        "STREAMING UPDATE",
        &[("part-00124-s.snappy.parquet", 1_300_000)],
        &[],
    );
    // Commits older than the retention window are cleaned up.
    for old in 0..60 {
        orders.remove_raw(&format!("{}.json", version_name(old)));
    }
    orders.merge_into(&mut store);
    store
}

/// `customers` was never compacted or vacuumed: merges rewrite mid-sized
/// files and deletes leave deletion vectors. Column mapping by name.
pub(crate) fn silver_lakehouse(now: DateTime<Utc>) -> MemoryLogStore {
    let mut store = MemoryLogStore::new();
    let mut c = LogBuilder::new("Tables/customers", now - Duration::days(18));
    c.create(
        &[
            ("CustomerId", "long"),
            ("Email", "string"),
            ("LoyaltyTier", "int"),
        ],
        &[],
        &[
            ("delta.enableDeletionVectors", "true"),
            ("delta.columnMapping.mode", "name"),
            ("delta.columnMapping.maxColumnId", "3"),
        ],
        (
            3,
            7,
            &["deletionVectors", "columnMapping"],
            &["deletionVectors", "columnMapping"],
        ),
    );
    let mut files: Vec<String> = Vec::new();
    for i in 0..30 {
        c.at(now - Duration::days(17) + Duration::hours(i * 13));
        let name = format!("part-{i:05}-m.snappy.parquet");
        if i % 3 == 2 {
            let old = files.remove(0);
            c.write("MERGE", &[(&name, 64 * MB + (i as u64) * MB)], &[&old]);
        } else {
            c.write("WRITE", &[(&name, 48 * MB + (i as u64) * MB)], &[]);
        }
        files.push(name);
    }
    c.at(now - Duration::days(1));
    c.delete_with_dv(&files[3], 120);
    c.delete_with_dv(&files[5], 40);
    c.at(now - Duration::hours(3));
    c.write("MERGE", &[("part-00031-m.snappy.parquet", 70 * MB)], &[]);
    c.merge_into(&mut store);
    store
}

/// A schema-enabled lakehouse. `dbo.raw_orders` has more commits since its
/// checkpoint than one read replays, so it is partly read. `landing.events`
/// keeps a V2 checkpoint, which is refused, and its early commits are
/// cleaned up, so its files are not read. `restricted` cannot be listed.
pub(crate) fn bronze_lakehouse(now: DateTime<Utc>) -> MemoryLogStore {
    let mut store = MemoryLogStore::new();
    let mut raw = LogBuilder::new("Tables/dbo/raw_orders", now - Duration::days(9));
    raw.create(
        &[
            ("OrderId", "long"),
            ("Payload", "string"),
            ("IngestedAt", "timestamp"),
        ],
        &["IngestedAt"],
        &[],
        (1, 2, &[], &[]),
    );
    raw.write("WRITE", &[("part-00000-r.snappy.parquet", 40 * MB)], &[]);
    raw.checkpoint(CheckpointFile::Single);
    for i in 0..540u64 {
        raw.at(now - Duration::days(8) + Duration::minutes((i as i64) * 21));
        raw.write(
            "STREAMING UPDATE",
            &[(&format!("part-{i:05}-r.snappy.parquet"), 2 * MB + i * 1000)],
            &[],
        );
    }
    raw.merge_into(&mut store);

    let mut events = LogBuilder::new("Tables/landing/events", now - Duration::days(30));
    events.create(
        &[("EventId", "string"), ("Body", "string")],
        &[],
        &[("delta.checkpointPolicy", "v2")],
        (3, 7, &["v2Checkpoint"], &["v2Checkpoint"]),
    );
    for i in 0..12u64 {
        events.at(now - Duration::days(12) + Duration::days(i as i64));
        events.write("WRITE", &[(&format!("e-{i:05}.parquet"), 30 * MB)], &[]);
    }
    events.put_raw(
        "00000000000000000010.checkpoint.80a083e8-7026-4e79-81be-64bd76c43a11.json",
        br#"{"checkpointMetadata":{"version":10}}"#,
    );
    for old in 0..5 {
        events.remove_raw(&format!("{}.json", version_name(old)));
    }
    events.merge_into(&mut store);

    store.put(
        "Tables/restricted/payroll/_delta_log/00000000000000000000.json",
        b"{}".to_vec(),
        None,
    );
    store.deny("Tables/restricted");
    store
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap()
    }

    /// Version 0 creates the table; version 1 adds two files.
    fn table() -> LogBuilder {
        let mut b = LogBuilder::new("Tables/t", t0());
        b.create(&[("Id", "long")], &[], &[], (1, 2, &[], &[]));
        b.write("WRITE", &[("a.parquet", MB), ("b.parquet", MB)], &[]);
        b
    }

    #[test]
    fn a_checkpoint_part_is_a_parquet_file_never_empty_bytes() {
        let b = table();
        let adds: Vec<(&String, &Live)> = b.live.iter().collect();
        for with_meta in [true, false] {
            let bytes = b.checkpoint_parquet(with_meta, &adds).unwrap();
            assert!(
                bytes.starts_with(b"PAR1") && bytes.ends_with(b"PAR1"),
                "with_meta {with_meta}: {} bytes",
                bytes.len()
            );
        }
    }

    #[test]
    fn a_checkpoint_that_cannot_be_written_is_an_error_not_an_empty_file() {
        let b = table();
        let adds: Vec<(&String, &Live)> = b.live.iter().collect();
        let result = write_checkpoint("message broken {", None, None, &adds);
        assert!(result.is_err(), "{:?}", result.map(|bytes| bytes.len()));
    }

    #[test]
    fn try_checkpoint_stores_every_part_and_the_pointer() {
        let mut b = table();
        b.try_checkpoint(CheckpointFile::Parts(2)).unwrap();
        let files = format!("{:?}", b.store());
        for name in [
            format!(
                "Tables/t/_delta_log/{}.checkpoint.0000000001.0000000002.parquet",
                version_name(1)
            ),
            format!(
                "Tables/t/_delta_log/{}.checkpoint.0000000002.0000000002.parquet",
                version_name(1)
            ),
            "Tables/t/_delta_log/_last_checkpoint".to_string(),
        ] {
            assert!(files.contains(&name), "{name}");
        }
        // The panicking form writes the same files.
        let mut same = table();
        same.checkpoint(CheckpointFile::Parts(2));
        assert_eq!(format!("{:?}", same.store()), files);
    }
}
