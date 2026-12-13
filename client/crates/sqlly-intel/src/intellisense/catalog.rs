use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use sqlly_core::ObjectKind;
use sqlly_lang::fsmodel::{
    FileSourceRef, FileSourcedSqlNode, FunctionSqlNode, NamedSqlNode, OperationSqlNode,
    ProcedureSqlNode, SchemaSqlNode, SqlColumnNode, SqlDataType, SqlNodeKind, SqlParameterNode,
    TableSqlNode, ViewSqlNode,
};
#[cfg(not(target_arch = "wasm32"))]
use std::time::SystemTime;
#[cfg(target_arch = "wasm32")]
use web_time::SystemTime;

pub use crate::intellisense::types::{CompletionCatalog, CompletionObject, FkRelation};

/// Build filesystem schema nodes from the model's `Provenance::File` entries
/// so file-defined objects surface with filesystem-specific completion
/// behavior (the `CompletionSource::Filesystem` badge and file-aware paths)
/// instead of appearing as generic live-database objects. Runs once per
/// catalog build, never per keystroke.
fn filesystem_schemas_from_snapshot(
    snapshot: &sqlly_lang::sqlmodel::ModelSnapshot,
) -> Vec<SchemaSqlNode> {
    use sqlly_lang::sqlmodel::{ObjectBody as B, ObjectKind as M, Provenance};

    let column_node = |schema: &str, c: &sqlly_lang::sqlmodel::ColumnDef| SqlColumnNode {
        node: NamedSqlNode::new(
            SqlNodeKind::Column,
            Some(schema.to_string()),
            None,
            c.name.spelling(),
        )
        .with_data_type(
            c.ty.as_ref()
                .map(|t| SqlDataType::built_in(t.native.clone()))
                .unwrap_or_default(),
        ),
        nullable: c.nullable,
        is_identity: c.identity,
        default: c.default.clone(),
        foreign_key: None,
        check_constraints: Vec::new(),
    };
    let param_node = |schema: &str, p: &sqlly_lang::sqlmodel::ParamDef| SqlParameterNode {
        node: NamedSqlNode::new(
            SqlNodeKind::Parameter,
            Some(schema.to_string()),
            None,
            p.name.spelling(),
        )
        .with_data_type(
            p.ty.as_ref()
                .map(|t| SqlDataType::built_in(t.native.clone()))
                .unwrap_or_default(),
        ),
        default: p.default.clone(),
        is_output: matches!(
            p.mode,
            sqlly_lang::sqlmodel::ParamMode::Out | sqlly_lang::sqlmodel::ParamMode::InOut
        ),
        is_readonly: false,
    };

    // Deterministic order regardless of snapshot map iteration.
    let mut entries: Vec<_> = snapshot
        .objects()
        .filter(|e| matches!(e.provenance, Provenance::File { .. }))
        .collect();
    entries.sort_by_key(|e| e.id);

    let mut schemas: Vec<SchemaSqlNode> = Vec::new();
    let mut schema_indices: HashMap<String, usize> = HashMap::new();
    for entry in entries {
        let Provenance::File {
            path, content_hash, ..
        } = &entry.provenance
        else {
            continue;
        };
        let schema_name = entry
            .reference
            .namespace
            .as_ref()
            .map(|n| n.spelling().to_string())
            .unwrap_or_else(|| "dbo".to_string());
        let schema_key = schema_name.to_ascii_lowercase();
        let idx = match schema_indices.get(&schema_key).copied() {
            Some(i) => i,
            None => {
                let i = schemas.len();
                schema_indices.insert(schema_key, i);
                schemas.push(SchemaSqlNode {
                    node: NamedSqlNode::new(SqlNodeKind::Schema, None, None, schema_name.clone()),
                    tables: Vec::new(),
                    views: Vec::new(),
                    functions: Vec::new(),
                    types: Vec::new(),
                    procedures: Vec::new(),
                });
                i
            }
        };
        let source = FileSourceRef {
            source_file_name: std::path::Path::new(path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone()),
            source_file_path: path.clone(),
            file_hash: format!("{content_hash:x}"),
        };
        let name = entry.reference.name.spelling();
        let node_kind = match entry.kind {
            M::Table => SqlNodeKind::Table,
            M::View | M::MaterializedView => SqlNodeKind::View,
            M::Procedure => SqlNodeKind::Procedure,
            M::Function | M::ScalarFunction | M::TableFunction | M::AggregateFunction => {
                SqlNodeKind::Function
            }
            _ => continue,
        };
        let source_node = FileSourcedSqlNode {
            node: NamedSqlNode::new(node_kind, Some(schema_name.clone()), None, name),
            source,
        };
        match (&entry.kind, &entry.body) {
            (M::Table, B::Table(body)) => schemas[idx].tables.push(TableSqlNode {
                source_node,
                columns: body
                    .columns
                    .iter()
                    .map(|c| column_node(&schema_name, c))
                    .collect(),
            }),
            (M::View | M::MaterializedView, B::View(body)) => {
                schemas[idx].views.push(ViewSqlNode {
                    source_node,
                    columns: body
                        .columns
                        .iter()
                        .map(|c| column_node(&schema_name, c))
                        .collect(),
                    select_span: None,
                })
            }
            (M::Procedure, B::Routine(body)) => schemas[idx].procedures.push(ProcedureSqlNode {
                operation: OperationSqlNode {
                    source_node,
                    input_parameters: body
                        .params
                        .iter()
                        .map(|p| param_node(&schema_name, p))
                        .collect(),
                    result_sets: Vec::new(),
                },
            }),
            (
                M::Function | M::ScalarFunction | M::TableFunction | M::AggregateFunction,
                B::Routine(body),
            ) => schemas[idx].functions.push(FunctionSqlNode {
                operation: OperationSqlNode {
                    source_node,
                    input_parameters: body
                        .params
                        .iter()
                        .map(|p| param_node(&schema_name, p))
                        .collect(),
                    result_sets: Vec::new(),
                },
                output: body
                    .returns
                    .as_ref()
                    .map(|t| SqlDataType::built_in(t.native.clone()))
                    .unwrap_or_default(),
            }),
            _ => {}
        }
    }
    schemas
}

/// Map `sqlly_lang::sqlmodel::ObjectKind` to the `sqlly_core::ObjectKind` used by
/// `CompletionObject`. The sqlmodel enum is a parser-level kind set; the core
/// enum is the metadata-level kind set used throughout the completion engine.
pub fn map_object_kind(kind: sqlly_lang::sqlmodel::ObjectKind) -> ObjectKind {
    use sqlly_lang::sqlmodel::ObjectKind as M;
    match kind {
        M::Table => ObjectKind::Table,
        M::View => ObjectKind::View,
        M::MaterializedView => ObjectKind::View,
        M::Procedure => ObjectKind::StoredProcedure,
        // A generic `Function` (file-parsed, subtype unknown) defaults to
        // scalar, matching the legacy `catalog_from_metadata` behavior;
        // metadata-sourced functions carry their real subtype through.
        M::Function | M::ScalarFunction => ObjectKind::ScalarFunction,
        M::TableFunction => ObjectKind::TableFunction,
        M::AggregateFunction => ObjectKind::AggregateFunction,
        M::Trigger => ObjectKind::Trigger,
        M::Sequence => ObjectKind::Sequence,
        M::Synonym => ObjectKind::Synonym,
        M::Index => ObjectKind::Index,
        M::Constraint => ObjectKind::Constraint,
        M::Default => ObjectKind::Default,
        M::Rule => ObjectKind::Rule,
        M::DomainType | M::CompositeType | M::EnumType | M::TableType => ObjectKind::Type,
        M::Package | M::PackageBody => ObjectKind::StoredProcedure,
        M::Collation | M::Extension | M::Event => ObjectKind::Type,
    }
}

/// Extract column names from a table or view body.
fn body_columns(body: &sqlly_lang::sqlmodel::ObjectBody) -> Vec<String> {
    match body {
        sqlly_lang::sqlmodel::ObjectBody::Table(t) => t
            .columns
            .iter()
            .map(|c| c.name.spelling().to_string())
            .collect(),
        sqlly_lang::sqlmodel::ObjectBody::View(v) => v
            .columns
            .iter()
            .map(|c| c.name.spelling().to_string())
            .collect(),
        _ => Vec::new(),
    }
}

/// Extract parameter names from a routine body.
fn body_parameters(body: &sqlly_lang::sqlmodel::ObjectBody) -> Vec<String> {
    match body {
        sqlly_lang::sqlmodel::ObjectBody::Routine(r) => r
            .params
            .iter()
            .map(|p| p.name.spelling().to_string())
            .collect(),
        _ => Vec::new(),
    }
}

/// Extract FK relations from a table body.
fn body_foreign_keys(body: &sqlly_lang::sqlmodel::ObjectBody) -> Vec<FkRelation> {
    match body {
        sqlly_lang::sqlmodel::ObjectBody::Table(t) => t
            .foreign_keys
            .iter()
            .enumerate()
            .flat_map(|(index, fk)| {
                // Every pair of one (possibly composite) key shares this, so
                // join builders can rejoin the pairs with AND.
                let constraint = fk
                    .name
                    .as_ref()
                    .map(|n| n.spelling().to_string())
                    .unwrap_or_else(|| format!("#fk{index}"));
                let target_schema = fk
                    .target
                    .namespace
                    .as_ref()
                    .map(|n| n.spelling().to_string())
                    .unwrap_or_default();
                let target_table = fk.target.name.spelling().to_string();
                fk.columns
                    .iter()
                    .zip(
                        fk.target_columns
                            .iter()
                            .chain(std::iter::once(&fk.target.name)),
                    )
                    .map(|(col, target_col)| FkRelation {
                        column: col.spelling().to_string(),
                        target_schema: target_schema.clone(),
                        target_table: target_table.clone(),
                        target_column: target_col.spelling().to_string(),
                        constraint: Some(constraint.clone()),
                    })
                    .collect::<Vec<_>>()
            })
            .collect(),
        _ => Vec::new(),
    }
}

impl CompletionCatalog {
    /// Build a `CompletionCatalog` from a `sqlly_lang::sqlmodel::ModelSnapshot`.
    ///
    /// This is the key bridge: the datamodel (`ModelSnapshot`) is the single
    /// source of truth, and this method converts it into the catalog shape the
    /// completion engine consumes. Every object in the snapshot becomes a
    /// `CompletionObject` with its columns, parameters, and foreign keys
    /// extracted from the typed `ObjectBody`.
    pub fn from_model_snapshot(snapshot: &sqlly_lang::sqlmodel::ModelSnapshot) -> Self {
        let mut databases: Vec<String> = Vec::new();
        let mut seen_databases: HashSet<String> = HashSet::new();
        let mut schemas: Vec<String> = Vec::new();
        let mut seen_schemas: HashSet<String> = HashSet::new();
        let mut objects: Vec<CompletionObject> = Vec::with_capacity(snapshot.len());

        for entry in snapshot.objects() {
            let database = entry
                .reference
                .catalog
                .as_ref()
                .map(|c| c.spelling().to_string());
            let schema = entry
                .reference
                .namespace
                .as_ref()
                .map(|n| n.spelling().to_string());
            let name = entry.reference.name.spelling().to_string();

            if let Some(db) = &database
                && seen_databases.insert(db.to_ascii_lowercase())
            {
                databases.push(db.clone());
            }
            if let Some(sc) = &schema
                && seen_schemas.insert(sc.to_ascii_lowercase())
            {
                schemas.push(sc.clone());
            }

            // File-sourced entries surface through `filesystem_schemas`
            // below (mirroring the legacy live/filesystem split) so they get
            // filesystem-specific behavior without duplicating as generic DB
            // objects.
            if matches!(
                entry.provenance,
                sqlly_lang::sqlmodel::Provenance::File { .. }
            ) {
                continue;
            }

            objects.push(CompletionObject {
                database,
                schema,
                name,
                kind: map_object_kind(entry.kind),
                columns: body_columns(&entry.body),
                parameters: body_parameters(&entry.body),
                foreign_keys: body_foreign_keys(&entry.body),
            });
        }

        Self {
            databases,
            schemas,
            objects,
            filesystem_schemas: filesystem_schemas_from_snapshot(snapshot),
            snippets: crate::intellisense::complete::default_snippets(),
        }
    }

    pub fn from_snapshot(snapshot: &SymbolSnapshot) -> Self {
        let mut schemas = snapshot.live.schemas.clone();
        let mut seen_schemas: HashSet<String> =
            schemas.iter().map(|s| s.to_ascii_lowercase()).collect();
        for schema in &snapshot.filesystem_schemas {
            if seen_schemas.insert(schema.node.name.to_ascii_lowercase()) {
                schemas.push(schema.node.name.clone());
            }
        }
        Self {
            databases: snapshot.live.databases.clone(),
            schemas,
            objects: snapshot.live.objects.clone(),
            filesystem_schemas: snapshot.filesystem_schemas.clone(),
            snippets: crate::intellisense::complete::default_snippets(),
        }
    }

    /// Lazily-built, fingerprint-cached secondary index over `self.objects`
    /// providing O(1) schema/name/FK lookups, 64-bit ASCII bitmasks, and
    /// deduplicated unscoped columns without changing [`CompletionCatalog`]'s
    /// public struct fields.
    pub fn index(&self) -> Arc<CatalogIndex> {
        let fp = catalog_fingerprint(&self.objects);
        CATALOG_INDEX_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if let Some(pos) = cache.iter().position(|(k, _)| *k == fp) {
                let entry = cache.remove(pos);
                let idx = entry.1.clone();
                cache.push(entry);
                return idx;
            }
            let built = Arc::new(CatalogIndex::build(&self.objects));
            if cache.len() >= CATALOG_INDEX_CACHE_CAP {
                cache.remove(0);
            }
            cache.push((fp, built.clone()));
            built
        })
    }
}

const CATALOG_INDEX_CACHE_CAP: usize = 8;

thread_local! {
    static CATALOG_INDEX_CACHE: RefCell<Vec<(u64, Arc<CatalogIndex>)>> =
        const { RefCell::new(Vec::new()) };
}

#[inline]
fn object_stamp(obj: &CompletionObject) -> u64 {
    let schema_mix = match &obj.schema {
        Some(s) => (s.as_ptr() as u64).rotate_left(13) ^ (s.len() as u64),
        None => 0x9e37_79b9_7f4a_7c15,
    };
    let mut s = (obj.name.as_ptr() as u64).wrapping_add((obj.name.len() as u64).rotate_left(32))
        ^ schema_mix
        ^ (obj.columns.as_ptr() as u64).rotate_left(7)
        ^ (obj.columns.len() as u64).rotate_left(41)
        ^ (obj.foreign_keys.as_ptr() as u64).rotate_left(19)
        ^ (obj.foreign_keys.len() as u64).rotate_left(53);
    if !obj.foreign_keys.is_empty() {
        for fk in &obj.foreign_keys {
            s = s.rotate_left(5)
                ^ (fk.target_schema.as_ptr() as u64)
                ^ (fk.target_table.as_ptr() as u64).rotate_left(17)
                ^ ((fk.target_schema.len() as u64) << 32)
                ^ (fk.target_table.len() as u64);
        }
    }
    s
}

fn catalog_fingerprint(objects: &[CompletionObject]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h0 = (objects.as_ptr() as u64).wrapping_mul(K);
    let mut h1 = (objects.len() as u64).wrapping_mul(K).wrapping_add(1);
    let mut h2 = 0x9e37_79b9_7f4a_7c15u64;
    let mut h3 = 0xcbf2_9ce4_8422_2325u64;

    let (chunks, rem) = objects.as_chunks::<4>();
    for chunk in chunks {
        h0 = h0.rotate_left(5).wrapping_add(object_stamp(&chunk[0]));
        h1 = h1.rotate_left(5).wrapping_add(object_stamp(&chunk[1]));
        h2 = h2.rotate_left(5).wrapping_add(object_stamp(&chunk[2]));
        h3 = h3.rotate_left(5).wrapping_add(object_stamp(&chunk[3]));
    }
    for obj in rem {
        h0 = h0.rotate_left(5).wrapping_add(object_stamp(obj));
    }
    let mut h = h0
        ^ h1.rotate_left(17).wrapping_mul(K)
        ^ h2.rotate_left(31).wrapping_mul(K)
        ^ h3.rotate_left(47).wrapping_mul(K);
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h
}

/// Secondary indexes over [`CompletionCatalog::objects`], built lazily once
/// per catalog snapshot and reused across keystrokes.
#[derive(Debug)]
pub struct CatalogIndex {
    /// lowercased schema -> indices into `catalog.objects`
    by_schema: HashMap<String, Vec<usize>>,
    /// stripped-plain lowercased schema -> indices (only for schemas with
    /// non-alphanumeric/underscore chars such as spaces or hyphens).
    by_schema_stripped: HashMap<String, Vec<usize>>,
    /// lowercased bare object name -> indices into `catalog.objects`
    by_name: HashMap<String, Vec<usize>>,
    /// stripped-plain lowercased bare name -> indices (only for objects with
    /// non-alphanumeric/underscore chars such as `Order Details`).
    by_name_stripped: HashMap<String, Vec<usize>>,
    /// (lowercased schema, lowercased bare name) -> indices into `catalog.objects`
    by_schema_name: HashMap<(String, String), Vec<usize>>,
    /// (lowercased target_schema, lowercased target_table) -> (source_obj_idx, fk_idx)
    inbound_fks: HashMap<(String, String), Vec<(usize, usize)>>,
    /// lowercased target_table -> (source_obj_idx, fk_idx) for FKs with empty `target_schema`
    inbound_fks_bare: HashMap<String, Vec<(usize, usize)>>,
    /// lowercased target_table -> (source_obj_idx, fk_idx) for ALL FKs (when target has no schema)
    inbound_fks_by_table: HashMap<String, Vec<(usize, usize)>>,
    /// Per-object 64-bit ASCII char mask for `schema.name` (or `name` if no schema).
    object_qualified_masks: Vec<u64>,
    /// Per-object 64-bit ASCII char mask for bare `name` only.
    object_name_masks: Vec<u64>,
    /// Deduplicated unique bare column names (exact spelling) paired with
    /// their 64-bit ASCII char mask, for unscoped `SELECT ` completion.
    unique_columns: Vec<(String, u64)>,
}

fn stripped_plain_lower(s: &str) -> Option<String> {
    if s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    Some(
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .map(|c| c.to_ascii_lowercase())
            .collect(),
    )
}

impl CatalogIndex {
    fn build(objects: &[CompletionObject]) -> Self {
        use crate::intellisense::score::label_ascii_mask;

        let n = objects.len();
        let mut by_schema: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_schema_stripped: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::with_capacity(n);
        let mut by_name_stripped: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_schema_name: HashMap<(String, String), Vec<usize>> = HashMap::with_capacity(n);
        let mut inbound_fks: HashMap<(String, String), Vec<(usize, usize)>> = HashMap::new();
        let mut inbound_fks_bare: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        let mut inbound_fks_by_table: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        let mut object_qualified_masks = Vec::with_capacity(n);
        let mut object_name_masks = Vec::with_capacity(n);
        let mut seen_columns: HashSet<&str> = HashSet::new();
        let mut unique_columns: Vec<(String, u64)> = Vec::new();

        let dot_mask = 1u64 << 37;
        for (idx, obj) in objects.iter().enumerate() {
            let name_lower = obj.name.to_ascii_lowercase();
            let name_mask = label_ascii_mask(&obj.name);
            if let Some(stripped) = stripped_plain_lower(&obj.name) {
                by_name_stripped.entry(stripped).or_default().push(idx);
            }
            let qual_mask = match obj.schema.as_deref() {
                Some(schema) => {
                    let schema_lower = schema.to_ascii_lowercase();
                    by_schema.entry(schema_lower.clone()).or_default().push(idx);
                    if let Some(stripped) = stripped_plain_lower(schema) {
                        by_schema_stripped.entry(stripped).or_default().push(idx);
                    }
                    by_schema_name
                        .entry((schema_lower, name_lower.clone()))
                        .or_default()
                        .push(idx);
                    let sm = label_ascii_mask(schema);
                    if sm == u64::MAX || name_mask == u64::MAX {
                        u64::MAX
                    } else {
                        sm | dot_mask | name_mask
                    }
                }
                None => name_mask,
            };
            by_name.entry(name_lower).or_default().push(idx);
            object_qualified_masks.push(qual_mask);
            object_name_masks.push(name_mask);

            for (fk_idx, fk) in obj.foreign_keys.iter().enumerate() {
                let target_table_lower = fk.target_table.to_ascii_lowercase();
                inbound_fks_by_table
                    .entry(target_table_lower.clone())
                    .or_default()
                    .push((idx, fk_idx));
                if fk.target_schema.is_empty() {
                    inbound_fks_bare
                        .entry(target_table_lower)
                        .or_default()
                        .push((idx, fk_idx));
                } else {
                    inbound_fks
                        .entry((fk.target_schema.to_ascii_lowercase(), target_table_lower))
                        .or_default()
                        .push((idx, fk_idx));
                }
            }

            for col in &obj.columns {
                if seen_columns.insert(col.as_str()) {
                    unique_columns.push((col.clone(), label_ascii_mask(col)));
                }
            }
        }

        Self {
            by_schema,
            by_schema_stripped,
            by_name,
            by_name_stripped,
            by_schema_name,
            inbound_fks,
            inbound_fks_bare,
            inbound_fks_by_table,
            object_qualified_masks,
            object_name_masks,
            unique_columns,
        }
    }

    #[inline]
    fn lookup_str<'a, V>(map: &'a HashMap<String, V>, key: &str) -> Option<&'a V> {
        if key.len() <= 128 && key.is_ascii() {
            let mut buf = [0u8; 128];
            for (dst, &src) in buf.iter_mut().zip(key.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            let s = std::str::from_utf8(&buf[..key.len()]).unwrap_or("");
            map.get(s)
        } else {
            map.get(&key.to_ascii_lowercase())
        }
    }

    pub fn by_schema(&self, schema: &str) -> &[usize] {
        Self::lookup_str(&self.by_schema, schema)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn by_schema_stripped(&self, schema: &str) -> &[usize] {
        if self.by_schema_stripped.is_empty() {
            return &[];
        }
        Self::lookup_str(&self.by_schema_stripped, schema)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn by_name(&self, name: &str) -> &[usize] {
        Self::lookup_str(&self.by_name, name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn by_name_stripped(&self, name: &str) -> &[usize] {
        if self.by_name_stripped.is_empty() {
            return &[];
        }
        Self::lookup_str(&self.by_name_stripped, name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn by_schema_name(&self, schema: &str, name: &str) -> &[usize] {
        self.by_schema_name
            .get(&(schema.to_ascii_lowercase(), name.to_ascii_lowercase()))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn inbound_fks(&self, schema: &str, table: &str) -> &[(usize, usize)] {
        self.inbound_fks
            .get(&(schema.to_ascii_lowercase(), table.to_ascii_lowercase()))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn inbound_fks_bare(&self, table: &str) -> &[(usize, usize)] {
        Self::lookup_str(&self.inbound_fks_bare, table)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn inbound_fks_by_table(&self, table: &str) -> &[(usize, usize)] {
        Self::lookup_str(&self.inbound_fks_by_table, table)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    #[inline]
    pub fn object_qualified_mask(&self, idx: usize) -> u64 {
        self.object_qualified_masks
            .get(idx)
            .copied()
            .unwrap_or(u64::MAX)
    }

    #[inline]
    pub fn object_name_mask(&self, idx: usize) -> u64 {
        self.object_name_masks.get(idx).copied().unwrap_or(u64::MAX)
    }

    #[inline]
    pub fn unique_columns(&self) -> &[(String, u64)] {
        &self.unique_columns
    }
}

#[derive(Debug, Clone, Default)]
pub struct LiveMetadataSnapshot {
    pub captured_at: Option<SystemTime>,
    pub active_database: Option<String>,
    pub databases: Vec<String>,
    pub schemas: Vec<String>,
    pub objects: Vec<CompletionObject>,
}

#[derive(Debug, Clone, Default)]
pub struct SymbolSnapshot {
    pub live: LiveMetadataSnapshot,
    pub filesystem_schemas: Vec<SchemaSqlNode>,
}

impl SymbolSnapshot {
    pub fn catalog(&self) -> CompletionCatalog {
        CompletionCatalog::from_snapshot(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intellisense::complete::complete;
    use crate::intellisense::types::{CompletionKind, CompletionSource};
    use sqlly_core::ObjectKind;

    // ---- ModelSnapshot → CompletionCatalog bridge tests ----

    /// Helper: create an `ObjectRef` from optional catalog/namespace and a name.
    fn mref(
        catalog: Option<&str>,
        namespace: Option<&str>,
        name: &str,
    ) -> sqlly_lang::sqlmodel::ObjectRef {
        let dialect = sqlly_lang::sqlmodel::Dialect::SqlServer;
        sqlly_lang::sqlmodel::ObjectRef {
            catalog: catalog.map(|c| sqlly_lang::sqlmodel::SqlName::new(c, dialect, false)),
            namespace: namespace.map(|n| sqlly_lang::sqlmodel::SqlName::new(n, dialect, false)),
            name: sqlly_lang::sqlmodel::SqlName::new(name, dialect, false),
        }
    }

    /// Helper: create a table fragment.
    fn table_fragment(
        namespace: &str,
        name: &str,
        columns: Vec<&str>,
        fks: Vec<(&str, &str, &str, &str)>,
    ) -> sqlly_lang::sqlmodel::ObjectFragment {
        let dialect = sqlly_lang::sqlmodel::Dialect::SqlServer;
        sqlly_lang::sqlmodel::ObjectFragment {
            reference: mref(None, Some(namespace), name),
            kind: sqlly_lang::sqlmodel::ObjectKind::Table,
            dialect,
            body: sqlly_lang::sqlmodel::ObjectBody::Table(sqlly_lang::sqlmodel::TableBody {
                columns: columns
                    .iter()
                    .enumerate()
                    .map(|(i, &c)| sqlly_lang::sqlmodel::ColumnDef {
                        name: sqlly_lang::sqlmodel::SqlName::new(c, dialect, false),
                        ty: None,
                        nullable: None,
                        default: None,
                        identity: false,
                        generated: None,
                        collation: None,
                        ordinal: i,
                    })
                    .collect(),
                primary_key: None,
                unique_keys: Vec::new(),
                foreign_keys: fks
                    .iter()
                    .map(|&(col, target_schema, target_table, target_col)| {
                        sqlly_lang::sqlmodel::ForeignKeyDef {
                            name: None,
                            columns: vec![sqlly_lang::sqlmodel::SqlName::new(col, dialect, false)],
                            target: mref(None, Some(target_schema), target_table),
                            target_columns: vec![sqlly_lang::sqlmodel::SqlName::new(
                                target_col, dialect, false,
                            )],
                        }
                    })
                    .collect(),
                checks: Vec::new(),
                options: std::collections::BTreeMap::new(),
                descriptions: Default::default(),
            }),
            provenance: sqlly_lang::sqlmodel::Provenance::Database {
                profile: "test".to_string(),
            },
            fidelity: sqlly_lang::sqlmodel::Fidelity::Exact,
            references: Vec::new(),
        }
    }

    /// Helper: create a view fragment.
    fn view_fragment(
        namespace: &str,
        name: &str,
        columns: Vec<&str>,
    ) -> sqlly_lang::sqlmodel::ObjectFragment {
        let dialect = sqlly_lang::sqlmodel::Dialect::SqlServer;
        sqlly_lang::sqlmodel::ObjectFragment {
            reference: mref(None, Some(namespace), name),
            kind: sqlly_lang::sqlmodel::ObjectKind::View,
            dialect,
            body: sqlly_lang::sqlmodel::ObjectBody::View(sqlly_lang::sqlmodel::ViewBody {
                columns: columns
                    .iter()
                    .enumerate()
                    .map(|(i, &c)| sqlly_lang::sqlmodel::ColumnDef {
                        name: sqlly_lang::sqlmodel::SqlName::new(c, dialect, false),
                        ty: None,
                        nullable: None,
                        default: None,
                        identity: false,
                        generated: None,
                        collation: None,
                        ordinal: i,
                    })
                    .collect(),
                definition: None,
            }),
            provenance: sqlly_lang::sqlmodel::Provenance::Database {
                profile: "test".to_string(),
            },
            fidelity: sqlly_lang::sqlmodel::Fidelity::Exact,
            references: Vec::new(),
        }
    }

    /// Helper: create a procedure fragment.
    fn proc_fragment(
        namespace: &str,
        name: &str,
        params: Vec<&str>,
    ) -> sqlly_lang::sqlmodel::ObjectFragment {
        let dialect = sqlly_lang::sqlmodel::Dialect::SqlServer;
        sqlly_lang::sqlmodel::ObjectFragment {
            reference: mref(None, Some(namespace), name),
            kind: sqlly_lang::sqlmodel::ObjectKind::Procedure,
            dialect,
            body: sqlly_lang::sqlmodel::ObjectBody::Routine(sqlly_lang::sqlmodel::RoutineBody {
                params: params
                    .iter()
                    .map(|&p| sqlly_lang::sqlmodel::ParamDef {
                        name: sqlly_lang::sqlmodel::SqlName::new(p, dialect, false),
                        ty: None,
                        mode: sqlly_lang::sqlmodel::ParamMode::In,
                        default: None,
                    })
                    .collect(),
                returns: None,
                language: None,
                body_text: None,
            }),
            provenance: sqlly_lang::sqlmodel::Provenance::Database {
                profile: "test".to_string(),
            },
            fidelity: sqlly_lang::sqlmodel::Fidelity::Exact,
            references: Vec::new(),
        }
    }

    /// Helper: build a `ModelSnapshot` from fragments.
    fn snapshot_from(
        fragments: Vec<sqlly_lang::sqlmodel::ObjectFragment>,
    ) -> sqlly_lang::sqlmodel::ModelSnapshot {
        let empty = sqlly_lang::sqlmodel::ModelSnapshot::empty();
        let (snap, _) = empty.apply(
            1,
            fragments,
            &std::collections::BTreeSet::new(),
            sqlly_lang::sqlmodel::IncompleteRegions::default(),
        );
        snap
    }

    #[test]
    fn from_model_snapshot_converts_tables_with_columns() {
        let snap = snapshot_from(vec![table_fragment(
            "dbo",
            "Customers",
            vec!["CustomerId", "CustomerName", "CreatedAt"],
            Vec::new(),
        )]);
        let catalog = CompletionCatalog::from_model_snapshot(&snap);

        assert!(catalog.schemas.contains(&"dbo".to_string()));
        let obj = catalog
            .objects
            .iter()
            .find(|o| o.name == "Customers")
            .expect("Customers table should be in catalog");
        assert_eq!(obj.kind, ObjectKind::Table);
        assert_eq!(obj.schema.as_deref(), Some("dbo"));
        assert_eq!(obj.columns, vec!["CustomerId", "CustomerName", "CreatedAt"]);
    }

    #[test]
    fn from_model_snapshot_converts_views_with_columns() {
        let snap = snapshot_from(vec![view_fragment(
            "sales",
            "ActiveCustomers",
            vec!["CustomerId", "CustomerName"],
        )]);
        let catalog = CompletionCatalog::from_model_snapshot(&snap);

        let obj = catalog
            .objects
            .iter()
            .find(|o| o.name == "ActiveCustomers")
            .expect("ActiveCustomers view should be in catalog");
        assert_eq!(obj.kind, ObjectKind::View);
        assert_eq!(obj.columns, vec!["CustomerId", "CustomerName"]);
    }

    #[test]
    fn from_model_snapshot_converts_procedures_with_parameters() {
        let snap = snapshot_from(vec![proc_fragment(
            "dbo",
            "SearchOrders",
            vec!["@CustomerId", "@StartDate"],
        )]);
        let catalog = CompletionCatalog::from_model_snapshot(&snap);

        let obj = catalog
            .objects
            .iter()
            .find(|o| o.name == "SearchOrders")
            .expect("SearchOrders procedure should be in catalog");
        assert_eq!(obj.kind, ObjectKind::StoredProcedure);
        assert_eq!(obj.parameters, vec!["@CustomerId", "@StartDate"]);
    }

    #[test]
    fn from_model_snapshot_populates_filesystem_schemas_from_file_provenance() {
        let mut file_table = table_fragment("dbo", "FileOrders", vec!["Id", "Total"], Vec::new());
        file_table.provenance = sqlly_lang::sqlmodel::Provenance::File {
            path: "/proj/sql/FileOrders.sql".into(),
            content_hash: 42,
            span: sqlly_lang::sqlmodel::Span::new(0, 10),
        };
        let live_table = table_fragment("dbo", "LiveOrders", vec!["Id"], Vec::new());
        let snap = snapshot_from(vec![file_table, live_table]);
        let catalog = CompletionCatalog::from_model_snapshot(&snap);

        assert_eq!(catalog.filesystem_schemas.len(), 1, "one fs schema (dbo)");
        let fs = &catalog.filesystem_schemas[0];
        assert!(fs.node.name.eq_ignore_ascii_case("dbo"));
        assert_eq!(fs.tables.len(), 1, "only the file-sourced table");
        let t = &fs.tables[0];
        assert_eq!(t.source_node.node.name, "FileOrders");
        assert_eq!(t.source_node.source.source_file_name, "FileOrders.sql");
        assert_eq!(
            t.source_node.source.source_file_path,
            "/proj/sql/FileOrders.sql"
        );
        assert_eq!(t.columns.len(), 2);

        // The file-sourced object completes with the Filesystem source badge.
        let sql = "SELECT * FROM dbo.File";
        let items = complete(sql, sql.len(), &catalog);
        let hit = items
            .iter()
            .find(|i| i.label.contains("FileOrders"))
            .expect("file table completes");
        assert_eq!(hit.source, CompletionSource::Filesystem);
    }

    #[test]
    fn from_model_snapshot_converts_foreign_keys() {
        let snap = snapshot_from(vec![
            table_fragment(
                "dbo",
                "Orders",
                vec!["OrderId", "CustomerId"],
                vec![("CustomerId", "dbo", "Customers", "CustomerId")],
            ),
            table_fragment(
                "dbo",
                "Customers",
                vec!["CustomerId", "CustomerName"],
                Vec::new(),
            ),
        ]);
        let catalog = CompletionCatalog::from_model_snapshot(&snap);

        let orders = catalog
            .objects
            .iter()
            .find(|o| o.name == "Orders")
            .expect("Orders table should be in catalog");
        assert_eq!(orders.foreign_keys.len(), 1);
        let fk = &orders.foreign_keys[0];
        assert_eq!(fk.column, "CustomerId");
        assert_eq!(fk.target_schema, "dbo");
        assert_eq!(fk.target_table, "Customers");
        assert_eq!(fk.target_column, "CustomerId");
    }

    #[test]
    fn from_model_snapshot_keeps_composite_foreign_key_pairs_together() {
        let name = |t: &str| {
            sqlly_lang::sqlmodel::SqlName::new(t, sqlly_lang::sqlmodel::Dialect::SqlServer, false)
        };
        let mut lines = table_fragment(
            "dbo",
            "OrderLines",
            vec!["TenantId", "OrderNo", "ProductId"],
            vec![("ProductId", "dbo", "Products", "Id")],
        );
        if let sqlly_lang::sqlmodel::ObjectBody::Table(t) = &mut lines.body {
            // Unnamed composite key, then the single-column one again under a
            // name: three pairs, two keys.
            let mut product_fk = t.foreign_keys.remove(0);
            product_fk.name = Some(name("FK_Lines_Products"));
            t.foreign_keys = vec![
                sqlly_lang::sqlmodel::ForeignKeyDef {
                    name: None,
                    columns: vec![name("TenantId"), name("OrderNo")],
                    target: product_fk.target.clone(),
                    target_columns: vec![name("TenantId"), name("OrderNo")],
                },
                product_fk,
            ];
            t.foreign_keys[0].target.name = name("Orders");
        }
        let catalog = CompletionCatalog::from_model_snapshot(&snapshot_from(vec![lines]));
        let lines = catalog
            .objects
            .iter()
            .find(|o| o.name == "OrderLines")
            .expect("OrderLines in catalog");
        assert_eq!(lines.foreign_keys.len(), 3);
        let keys = FkRelation::group(&lines.foreign_keys);
        assert_eq!(keys.len(), 2, "{keys:#?}");
        let composite: Vec<_> = keys[0]
            .iter()
            .map(|fk| (fk.column.as_str(), fk.target_column.as_str()))
            .collect();
        assert_eq!(
            composite,
            vec![("TenantId", "TenantId"), ("OrderNo", "OrderNo")]
        );
        assert_eq!(keys[0][0].target_table, "Orders");
        assert_eq!(keys[1].len(), 1);
        assert_eq!(keys[1][0].constraint.as_deref(), Some("FK_Lines_Products"));
    }

    #[test]
    fn fk_group_treats_unconstrained_relations_as_single_keys() {
        let rel = |column: &str, constraint: Option<&str>| FkRelation {
            column: column.to_string(),
            target_schema: "dbo".to_string(),
            target_table: "Addresses".to_string(),
            target_column: "Id".to_string(),
            constraint: constraint.map(str::to_string),
        };
        let relations = vec![rel("BillingId", None), rel("ShippingId", None)];
        assert_eq!(FkRelation::group(&relations).len(), 2);
        let relations = vec![
            rel("A", Some("FK_1")),
            rel("B", Some("FK_2")),
            rel("C", Some("FK_1")),
        ];
        let keys = FkRelation::group(&relations);
        assert_eq!(keys.len(), 2);
        assert_eq!(
            keys[0]
                .iter()
                .map(|r| r.column.as_str())
                .collect::<Vec<_>>(),
            vec!["A", "C"]
        );
    }

    #[test]
    fn from_model_snapshot_collects_unique_schemas() {
        let snap = snapshot_from(vec![
            table_fragment("dbo", "TableA", vec!["Id"], Vec::new()),
            table_fragment("dbo", "TableB", vec!["Id"], Vec::new()),
            table_fragment("sales", "TableC", vec!["Id"], Vec::new()),
        ]);
        let catalog = CompletionCatalog::from_model_snapshot(&snap);

        assert!(catalog.schemas.contains(&"dbo".to_string()));
        assert!(catalog.schemas.contains(&"sales".to_string()));
        // No duplicates
        let dbo_count = catalog
            .schemas
            .iter()
            .filter(|s| s.eq_ignore_ascii_case("dbo"))
            .count();
        assert_eq!(dbo_count, 1);
    }

    #[test]
    fn from_model_snapshot_maps_function_kind() {
        let dialect = sqlly_lang::sqlmodel::Dialect::SqlServer;
        let snap = snapshot_from(vec![sqlly_lang::sqlmodel::ObjectFragment {
            reference: mref(None, Some("dbo"), "CalculateTotal"),
            kind: sqlly_lang::sqlmodel::ObjectKind::Function,
            dialect,
            body: sqlly_lang::sqlmodel::ObjectBody::Routine(sqlly_lang::sqlmodel::RoutineBody {
                params: vec![],
                returns: None,
                language: None,
                body_text: None,
            }),
            provenance: sqlly_lang::sqlmodel::Provenance::Database {
                profile: "test".to_string(),
            },
            fidelity: sqlly_lang::sqlmodel::Fidelity::Exact,
            references: Vec::new(),
        }]);
        let catalog = CompletionCatalog::from_model_snapshot(&snap);

        let obj = catalog
            .objects
            .iter()
            .find(|o| o.name == "CalculateTotal")
            .expect("Function should be in catalog");
        assert_eq!(obj.kind, ObjectKind::ScalarFunction);
    }

    #[test]
    fn from_model_snapshot_empty_snapshot_produces_empty_catalog() {
        let snap = sqlly_lang::sqlmodel::ModelSnapshot::empty();
        let catalog = CompletionCatalog::from_model_snapshot(&snap);

        assert!(catalog.databases.is_empty());
        assert!(catalog.schemas.is_empty());
        assert!(catalog.objects.is_empty());
        // Snippets are always populated by default
        assert!(!catalog.snippets.is_empty());
    }

    #[test]
    fn from_model_snapshot_completions_work_after_from() {
        let snap = snapshot_from(vec![table_fragment(
            "dbo",
            "Orders",
            vec!["OrderId", "CustomerId", "CreatedAt"],
            Vec::new(),
        )]);
        let catalog = CompletionCatalog::from_model_snapshot(&snap);

        let items = complete("SELECT * FROM ord", 17, &catalog);
        assert!(
            items.iter().any(|item| item.label == "dbo.Orders"),
            "completion from model snapshot should find Orders table, got {:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    #[test]
    fn from_model_snapshot_completions_work_for_columns() {
        let snap = snapshot_from(vec![table_fragment(
            "dbo",
            "Orders",
            vec!["OrderId", "CustomerId", "CreatedAt"],
            Vec::new(),
        )]);
        let catalog = CompletionCatalog::from_model_snapshot(&snap);

        let sql = "SELECT * FROM dbo.Orders o WHERE o.";
        let items = complete(sql, sql.len(), &catalog);
        assert!(
            items.iter().any(|item| item.kind == CompletionKind::Column),
            "completion from model snapshot should offer columns after alias dot, got {:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }
}
