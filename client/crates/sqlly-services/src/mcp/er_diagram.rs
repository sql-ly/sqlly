//! ER diagram builder supporting Mermaid `erDiagram` syntax and structured
//! SQLly Diagram Studio JSON, with optional schema filtering and N-hop
//! foreign-key neighborhood extraction.
//!
//! Pure Rust and wasm32-safe.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::metadata::{BulkColumnRow, ForeignKeyRow, PrimaryKeyRow};

pub const DEFAULT_MAX_TABLES: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErFormat {
    Mermaid,
    DiagramStudioJson,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErDiagramResult {
    pub format: ErFormat,
    pub table_count: usize,
    pub relationship_count: usize,
    pub tables: Vec<String>,
    pub content: String,
}

type TableKey = (String, String);

struct TableModel {
    schema: String,
    name: String,
    qualified_name: String,
    columns: Vec<ColumnModel>,
}

struct ColumnModel {
    name: String,
    data_type: String,
    nullable: bool,
    is_pk: bool,
    is_fk: bool,
    is_identity: bool,
}

#[derive(Debug, Clone)]
struct RelationshipModel {
    constraint_name: String,
    from_key: TableKey,
    to_key: TableKey,
    from_columns: Vec<String>,
    to_columns: Vec<String>,
}

#[derive(Serialize)]
struct StudioDiagramJson {
    format: &'static str,
    version: u32,
    entities: Vec<StudioEntityJson>,
    relationships: Vec<StudioRelationshipJson>,
}

#[derive(Serialize)]
struct StudioEntityJson {
    id: String,
    schema: String,
    name: String,
    qualified_name: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    columns: Vec<StudioColumnJson>,
}

#[derive(Serialize)]
struct StudioColumnJson {
    name: String,
    data_type: String,
    nullable: bool,
    is_primary_key: bool,
    is_foreign_key: bool,
    is_identity: bool,
}

#[derive(Serialize)]
struct StudioRelationshipJson {
    id: String,
    constraint_name: String,
    from_entity_id: String,
    to_entity_id: String,
    from_table: String,
    to_table: String,
    from_columns: Vec<String>,
    to_columns: Vec<String>,
    cardinality: &'static str,
}

fn table_key(schema: &str, table: &str) -> TableKey {
    (
        schema.trim().to_ascii_lowercase(),
        table.trim().to_ascii_lowercase(),
    )
}

fn qualified_name(schema: &str, table: &str) -> String {
    if schema.trim().is_empty() {
        table.trim().to_string()
    } else {
        format!("{}.{}", schema.trim(), table.trim())
    }
}

fn matches_focus(schema: &str, table: &str, focus: &str) -> bool {
    let f = focus
        .trim()
        .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
    if f.is_empty() {
        return false;
    }
    if let Some((fs, ft)) = f.rsplit_once('.') {
        let fs_clean = fs
            .trim()
            .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
        let ft_clean = ft
            .trim()
            .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
        schema.trim().eq_ignore_ascii_case(fs_clean) && table.trim().eq_ignore_ascii_case(ft_clean)
    } else {
        table.trim().eq_ignore_ascii_case(f)
    }
}

fn sanitize_mermaid_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_us = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            out.push(ch);
            prev_us = false;
        } else if !prev_us {
            out.push('_');
            prev_us = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        return "unnamed".to_string();
    }
    if trimmed.as_bytes()[0].is_ascii_digit() {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

fn sanitize_mermaid_type(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "unknown".to_string();
    };
    let mut out = String::with_capacity(s.len());
    let mut prev_us = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_us = false;
        } else if !prev_us {
            out.push('_');
            prev_us = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn extract_neighborhood(
    catalog: &BTreeMap<TableKey, TableModel>,
    fks: &[ForeignKeyRow],
    focus_table: &str,
    hops: usize,
    max_tables: usize,
) -> BTreeSet<TableKey> {
    let mut adj: BTreeMap<TableKey, BTreeSet<TableKey>> = BTreeMap::new();
    for fk in fks {
        let from_k = table_key(&fk.from_schema, &fk.from_table);
        let to_k = table_key(&fk.to_schema, &fk.to_table);
        if catalog.contains_key(&from_k) && catalog.contains_key(&to_k) {
            adj.entry(from_k.clone()).or_default().insert(to_k.clone());
            adj.entry(to_k).or_default().insert(from_k);
        }
    }

    let mut selected: BTreeSet<TableKey> = BTreeSet::new();
    let mut queue: VecDeque<(TableKey, usize)> = VecDeque::new();

    for (k, model) in catalog {
        if matches_focus(&model.schema, &model.name, focus_table) {
            if selected.len() >= max_tables {
                break;
            }
            if selected.insert(k.clone()) {
                queue.push_back((k.clone(), 0));
            }
        }
    }

    while let Some((curr, dist)) = queue.pop_front() {
        if dist >= hops || selected.len() >= max_tables {
            continue;
        }
        if let Some(neighbors) = adj.get(&curr) {
            for next in neighbors {
                if selected.len() >= max_tables {
                    break;
                }
                if selected.insert(next.clone()) {
                    queue.push_back((next.clone(), dist + 1));
                }
            }
        }
    }

    selected
}

fn group_relationships(
    fks: &[ForeignKeyRow],
    selected: &BTreeSet<TableKey>,
) -> Vec<RelationshipModel> {
    let mut grouped: BTreeMap<(TableKey, TableKey, String), RelationshipModel> = BTreeMap::new();

    for fk in fks {
        let from_k = table_key(&fk.from_schema, &fk.from_table);
        let to_k = table_key(&fk.to_schema, &fk.to_table);
        if !selected.contains(&from_k) || !selected.contains(&to_k) {
            continue;
        }
        let cname = if fk.constraint_name.trim().is_empty() {
            format!("{}_{}", fk.from_column, fk.to_column)
        } else {
            fk.constraint_name.trim().to_string()
        };
        let key = (from_k.clone(), to_k.clone(), cname.to_ascii_lowercase());
        let entry = grouped.entry(key).or_insert_with(|| RelationshipModel {
            constraint_name: cname,
            from_key: from_k,
            to_key: to_k,
            from_columns: Vec::new(),
            to_columns: Vec::new(),
        });
        entry.from_columns.push(fk.from_column.clone());
        entry.to_columns.push(fk.to_column.clone());
    }

    grouped.into_values().collect()
}

fn render_mermaid(
    ordered_keys: &[TableKey],
    catalog: &BTreeMap<TableKey, TableModel>,
    relationships: &[RelationshipModel],
) -> String {
    let mut out = String::from("erDiagram\n");

    // Assign unique Mermaid identifiers per table.
    let mut mermaid_ids: BTreeMap<&TableKey, String> = BTreeMap::new();
    let mut used_ids: BTreeSet<String> = BTreeSet::new();
    for key in ordered_keys {
        let model = &catalog[key];
        let base = sanitize_mermaid_ident(&model.qualified_name);
        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while !used_ids.insert(candidate.clone()) {
            candidate = format!("{base}_{suffix}");
            suffix += 1;
        }
        mermaid_ids.insert(key, candidate);
    }

    for key in ordered_keys {
        let model = &catalog[key];
        let entity_id = &mermaid_ids[key];
        let _ = writeln!(out, "    {entity_id} {{");
        for col in &model.columns {
            let ty = sanitize_mermaid_type(Some(&col.data_type));
            let cname = sanitize_mermaid_ident(&col.name);
            let badge = match (col.is_pk, col.is_fk) {
                (true, true) => " PK,FK",
                (true, false) => " PK",
                (false, true) => " FK",
                (false, false) => "",
            };
            let _ = writeln!(out, "        {ty} {cname}{badge}");
        }
        let _ = writeln!(out, "    }}");
    }

    for rel in relationships {
        let parent_id = &mermaid_ids[&rel.to_key];
        let child_id = &mermaid_ids[&rel.from_key];
        let label = rel.constraint_name.replace('"', "'");
        let _ = writeln!(out, "    {parent_id} ||--o{{ {child_id} : \"{label}\"");
    }

    out
}

fn render_diagram_studio_json(
    ordered_keys: &[TableKey],
    catalog: &BTreeMap<TableKey, TableModel>,
    relationships: &[RelationshipModel],
) -> String {
    let count = ordered_keys.len();
    let cols_per_row = (count as f64).sqrt().ceil().max(1.0) as usize;
    const ENTITY_WIDTH: f64 = 260.0;
    const HEADER_HEIGHT: f64 = 48.0;
    const ROW_HEIGHT: f64 = 24.0;
    const H_GAP: f64 = 80.0;
    const V_GAP: f64 = 64.0;

    // Precompute row heights so taller tables never overlap vertically.
    let num_rows = count.div_ceil(cols_per_row);
    let mut row_heights = vec![0.0_f64; num_rows];
    for (idx, key) in ordered_keys.iter().enumerate() {
        let row = idx / cols_per_row;
        let h = HEADER_HEIGHT + (catalog[key].columns.len() as f64) * ROW_HEIGHT;
        if h > row_heights[row] {
            row_heights[row] = h;
        }
    }

    let mut row_y = Vec::with_capacity(num_rows);
    let mut cursor_y = 0.0_f64;
    for h in &row_heights {
        row_y.push(cursor_y);
        cursor_y += h + V_GAP;
    }

    let mut entity_ids: BTreeMap<&TableKey, String> = BTreeMap::new();
    let mut entities = Vec::with_capacity(count);

    for (idx, key) in ordered_keys.iter().enumerate() {
        let model = &catalog[key];
        let row = idx / cols_per_row;
        let col = idx % cols_per_row;
        let id = format!("entity_{}", idx + 1);
        entity_ids.insert(key, id.clone());

        let x = (col as f64) * (ENTITY_WIDTH + H_GAP);
        let y = row_y[row];
        let height = HEADER_HEIGHT + (model.columns.len() as f64) * ROW_HEIGHT;

        entities.push(StudioEntityJson {
            id,
            schema: model.schema.clone(),
            name: model.name.clone(),
            qualified_name: model.qualified_name.clone(),
            x,
            y,
            width: ENTITY_WIDTH,
            height,
            columns: model
                .columns
                .iter()
                .map(|c| StudioColumnJson {
                    name: c.name.clone(),
                    data_type: c.data_type.clone(),
                    nullable: c.nullable,
                    is_primary_key: c.is_pk,
                    is_foreign_key: c.is_fk,
                    is_identity: c.is_identity,
                })
                .collect(),
        });
    }

    let rel_json: Vec<StudioRelationshipJson> = relationships
        .iter()
        .enumerate()
        .map(|(idx, rel)| StudioRelationshipJson {
            id: format!("rel_{}", idx + 1),
            constraint_name: rel.constraint_name.clone(),
            from_entity_id: entity_ids[&rel.from_key].clone(),
            to_entity_id: entity_ids[&rel.to_key].clone(),
            from_table: catalog[&rel.from_key].qualified_name.clone(),
            to_table: catalog[&rel.to_key].qualified_name.clone(),
            from_columns: rel.from_columns.clone(),
            to_columns: rel.to_columns.clone(),
            cardinality: "many-to-one",
        })
        .collect();

    let doc = StudioDiagramJson {
        format: "sqlly-diagram-studio",
        version: 1,
        entities,
        relationships: rel_json,
    };

    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string())
}

/// Build an ER diagram (Mermaid or Diagram Studio JSON) from bulk schema
/// metadata, optionally scoped to a schema and/or an N-hop neighborhood around
/// `focus_table`.
#[allow(clippy::too_many_arguments)]
pub fn build_er_diagram(
    columns: &[BulkColumnRow],
    pks: &[PrimaryKeyRow],
    fks: &[ForeignKeyRow],
    schema_filter: Option<&str>,
    focus_table: Option<&str>,
    hops: usize,
    max_tables: usize,
    format: ErFormat,
) -> ErDiagramResult {
    let effective_max = if max_tables == 0 {
        DEFAULT_MAX_TABLES
    } else {
        max_tables
    };
    let schema_needle = schema_filter.map(str::trim).filter(|s| !s.is_empty());

    let pk_set: BTreeSet<(String, String, String)> = pks
        .iter()
        .map(|p| {
            (
                p.schema.trim().to_ascii_lowercase(),
                p.table.trim().to_ascii_lowercase(),
                p.column.trim().to_ascii_lowercase(),
            )
        })
        .collect();

    let fk_col_set: BTreeSet<(String, String, String)> = fks
        .iter()
        .map(|f| {
            (
                f.from_schema.trim().to_ascii_lowercase(),
                f.from_table.trim().to_ascii_lowercase(),
                f.from_column.trim().to_ascii_lowercase(),
            )
        })
        .collect();

    let mut catalog: BTreeMap<TableKey, TableModel> = BTreeMap::new();
    for c in columns {
        if let Some(sf) = schema_needle
            && !c.schema.trim().eq_ignore_ascii_case(sf)
        {
            continue;
        }
        let key = table_key(&c.schema, &c.object);
        let col_triple = (
            key.0.clone(),
            key.1.clone(),
            c.column.trim().to_ascii_lowercase(),
        );
        let entry = catalog.entry(key).or_insert_with(|| TableModel {
            schema: c.schema.clone(),
            name: c.object.clone(),
            qualified_name: qualified_name(&c.schema, &c.object),
            columns: Vec::new(),
        });
        entry.columns.push(ColumnModel {
            name: c.column.clone(),
            data_type: c
                .type_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "unknown".to_string()),
            nullable: c.nullable.unwrap_or(true),
            is_pk: pk_set.contains(&col_triple),
            is_fk: fk_col_set.contains(&col_triple),
            is_identity: c.is_identity,
        });
    }

    let selected: BTreeSet<TableKey> = match focus_table.map(str::trim).filter(|s| !s.is_empty()) {
        Some(focus) => extract_neighborhood(&catalog, fks, focus, hops, effective_max),
        None => catalog.keys().take(effective_max).cloned().collect(),
    };

    let ordered_keys: Vec<TableKey> = selected.iter().cloned().collect();
    let relationships = group_relationships(fks, &selected);
    let tables: Vec<String> = ordered_keys
        .iter()
        .map(|k| catalog[k].qualified_name.clone())
        .collect();

    let content = match format {
        ErFormat::Mermaid => render_mermaid(&ordered_keys, &catalog, &relationships),
        ErFormat::DiagramStudioJson => {
            render_diagram_studio_json(&ordered_keys, &catalog, &relationships)
        }
    };

    ErDiagramResult {
        format,
        table_count: tables.len(),
        relationship_count: relationships.len(),
        tables,
        content,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(schema: &str, table: &str, name: &str, ty: &str, nullable: bool) -> BulkColumnRow {
        BulkColumnRow {
            schema: schema.into(),
            object: table.into(),
            column: name.into(),
            type_name: Some(ty.into()),
            nullable: Some(nullable),
            is_identity: false,
        }
    }

    fn pk(schema: &str, table: &str, column: &str) -> PrimaryKeyRow {
        PrimaryKeyRow {
            schema: schema.into(),
            table: table.into(),
            column: column.into(),
            key_ordinal: 1,
        }
    }

    fn fk(name: &str, fs: &str, ft: &str, fc: &str, ts: &str, tt: &str, tc: &str) -> ForeignKeyRow {
        ForeignKeyRow {
            constraint_name: name.into(),
            from_schema: fs.into(),
            from_table: ft.into(),
            from_column: fc.into(),
            to_schema: ts.into(),
            to_table: tt.into(),
            to_column: tc.into(),
        }
    }

    fn sample_schema() -> (Vec<BulkColumnRow>, Vec<PrimaryKeyRow>, Vec<ForeignKeyRow>) {
        let cols = vec![
            col("public", "users", "id", "integer", false),
            col("public", "users", "email", "character varying(255)", false),
            col("public", "orders", "id", "integer", false),
            col("public", "orders", "user_id", "integer", false),
            col("public", "order_items", "order_id", "integer", false),
            col("public", "order_items", "product_id", "integer", false),
            col("public", "products", "id", "integer", false),
            col("public", "products", "name", "text", false),
            col("audit", "events", "id", "bigint", false),
        ];
        let pks = vec![
            pk("public", "users", "id"),
            pk("public", "orders", "id"),
            pk("public", "order_items", "order_id"),
            pk("public", "products", "id"),
            pk("audit", "events", "id"),
        ];
        let fks = vec![
            fk(
                "fk_orders_user",
                "public",
                "orders",
                "user_id",
                "public",
                "users",
                "id",
            ),
            fk(
                "fk_items_order",
                "public",
                "order_items",
                "order_id",
                "public",
                "orders",
                "id",
            ),
            fk(
                "fk_items_product",
                "public",
                "order_items",
                "product_id",
                "public",
                "products",
                "id",
            ),
        ];
        (cols, pks, fks)
    }

    #[test]
    fn emits_valid_mermaid_with_pk_fk_annotations_and_sanitized_types() {
        let (cols, pks, fks) = sample_schema();
        let res = build_er_diagram(
            &cols,
            &pks,
            &fks,
            Some("public"),
            None,
            2,
            40,
            ErFormat::Mermaid,
        );

        assert_eq!(res.format, ErFormat::Mermaid);
        assert_eq!(res.table_count, 4);
        assert_eq!(res.relationship_count, 3);
        assert!(res.content.starts_with("erDiagram\n"));
        assert!(res.content.contains("character_varying_255 email"));
        assert!(res.content.contains("integer id PK"));
        assert!(res.content.contains("integer user_id FK"));
        assert!(res.content.contains("integer order_id PK,FK"));
        assert!(
            res.content
                .contains("public_users ||--o{ public_orders : \"fk_orders_user\"")
        );
        assert!(!res.content.contains("audit_events"));
    }

    #[test]
    fn focus_table_extracts_n_hop_neighborhood() {
        let (cols, pks, fks) = sample_schema();

        let hop1 = build_er_diagram(
            &cols,
            &pks,
            &fks,
            None,
            Some("users"),
            1,
            40,
            ErFormat::Mermaid,
        );
        assert_eq!(hop1.tables, vec!["public.orders", "public.users"]);
        assert_eq!(hop1.relationship_count, 1);

        let hop2 = build_er_diagram(
            &cols,
            &pks,
            &fks,
            None,
            Some("public.users"),
            2,
            40,
            ErFormat::Mermaid,
        );
        assert_eq!(
            hop2.tables,
            vec!["public.order_items", "public.orders", "public.users"]
        );
        assert_eq!(hop2.relationship_count, 2);
    }

    #[test]
    fn emits_structured_diagram_studio_json_with_deterministic_layout() {
        let (cols, pks, fks) = sample_schema();
        let res = build_er_diagram(
            &cols,
            &pks,
            &fks,
            Some("public"),
            None,
            2,
            40,
            ErFormat::DiagramStudioJson,
        );

        assert_eq!(res.format, ErFormat::DiagramStudioJson);
        assert_eq!(res.table_count, 4);
        assert_eq!(res.relationship_count, 3);

        let parsed: serde_json::Value = serde_json::from_str(&res.content).unwrap();
        assert_eq!(parsed["format"], "sqlly-diagram-studio");
        assert_eq!(parsed["version"], 1);
        let entities = parsed["entities"].as_array().unwrap();
        assert_eq!(entities.len(), 4);
        assert_eq!(entities[0]["x"], 0.0);
        assert_eq!(entities[0]["y"], 0.0);
        assert!(entities[1]["x"].as_f64().unwrap() > 0.0);
        assert!(entities[2]["y"].as_f64().unwrap() > 0.0);

        let rels = parsed["relationships"].as_array().unwrap();
        assert_eq!(rels.len(), 3);
        assert_eq!(rels[0]["cardinality"], "many-to-one");
    }
}
