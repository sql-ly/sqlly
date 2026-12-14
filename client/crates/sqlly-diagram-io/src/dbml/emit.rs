//! DBML emission from the canonical model: deterministic text generation.
//!
//! # Deterministic ordering (the documented baseline)
//!
//! Sections in this fixed order, each sorted by name (byte order):
//!
//! 1. `Project` — the diagram name, `database_type` from the diagram's
//!    dialect, then preserved project settings from the `io.sqlly.dbml`
//!    extension namespace (sorted by key)
//! 2. `Enum` — values in stored order
//! 3. `Table` — fields in the entity's declared order, settings per field in
//!    the fixed order `pk, not null, unique, increment, default, note, ref`;
//!    single-column foreign keys are inline `ref:` settings, composite ones
//!    become standalone `Ref` statements (sorted by child table, then name)
//! 4. `TableGroup` — members as qualified names
//! 5. `Note` — unanchored notes
//!
//! All identifiers are double-quoted; strings single-quoted with `''`
//! escapes. The same model always produces byte-identical output; nothing is
//! executed.
//!
//! Degradations are reported, not silent: views, computed columns, notes
//! anchored to columns, and non-enum user types have no DBML representation
//! and produce warnings.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use sqlly_diagram_model::{
    Cardinality, ColumnId, Constraint, ConstraintId, ConstraintKind, CustomType, CustomTypeKind,
    DefaultExpr, Diagram, Dialect, Entity, EntityId, EntityKind, GenerationKind, NoteAnchor,
    Provenance, ReferentialAction, Relationship, RelationshipId, RelationshipKind, SchemaId,
};

use crate::dbml::{DBML_EXTENSION_NAMESPACE, DbmlDiagnostic};
use crate::sql::DiagnosticSeverity;

/// The emitted DBML text plus conversion diagnostics.
#[derive(Clone, Debug)]
pub struct DbmlEmission {
    /// The DBML document (UTF-8, `\n` line endings).
    pub dbml: String,
    /// Warnings discovered while mapping the model to DBML.
    pub diagnostics: Vec<DbmlDiagnostic>,
}

type SingleFkKey = (EntityId, EntityId, ColumnId, ColumnId);
type MultiFkKey = (EntityId, EntityId, Vec<(ColumnId, ColumnId)>);

/// Emits `diagram` as DBML.
pub fn emit_dbml(diagram: &Diagram) -> DbmlEmission {
    let mut schema_names: HashMap<SchemaId, &str> = HashMap::with_capacity(diagram.schemas.len());
    for (&id, s) in &diagram.schemas {
        schema_names.insert(id, s.name.as_str());
    }

    let total_cols: usize = diagram.entities.values().map(|e| e.column_data.len()).sum();
    let mut column_names: HashMap<ColumnId, &str> = HashMap::with_capacity(total_cols);
    for entity in diagram.entities.values() {
        for col in entity.column_data.values() {
            column_names.insert(col.id, col.name.as_str());
        }
    }

    let mut rel_by_constraint: HashMap<ConstraintId, &Relationship> =
        HashMap::with_capacity(diagram.relationships.len());
    let mut rel_by_fk_single: HashMap<SingleFkKey, &Relationship> =
        HashMap::with_capacity(diagram.relationships.len());
    let mut rel_by_fk_multi: HashMap<MultiFkKey, &Relationship> = HashMap::new();
    for rel in diagram.relationships.values() {
        if let Provenance::Imported {
            constraint: Some(cid),
            ..
        } = rel.provenance
        {
            rel_by_constraint.entry(cid).or_insert(rel);
        }
        if rel.kind == RelationshipKind::ForeignKey {
            if rel.column_pairs.len() == 1 {
                let (s, t) = rel.column_pairs[0];
                rel_by_fk_single
                    .entry((rel.source_entity, rel.target_entity, s, t))
                    .or_insert(rel);
            } else {
                rel_by_fk_multi
                    .entry((
                        rel.source_entity,
                        rel.target_entity,
                        rel.column_pairs.clone(),
                    ))
                    .or_insert(rel);
            }
        }
    }

    let mut em = Emitter {
        diagram,
        out: String::with_capacity(diagram.entities.len() * 768 + 256),
        diagnostics: Vec::new(),
        schema_names,
        column_names,
        rel_by_constraint,
        rel_by_fk_single,
        rel_by_fk_multi,
        emitted_relationships: HashSet::with_capacity(diagram.relationships.len()),
    };
    em.emit_project();
    em.emit_enums();
    em.emit_tables();
    em.emit_refs();
    em.emit_groups();
    em.emit_notes();
    DbmlEmission {
        dbml: em.out,
        diagnostics: em.diagnostics,
    }
}

struct Emitter<'a> {
    diagram: &'a Diagram,
    out: String,
    diagnostics: Vec<DbmlDiagnostic>,
    schema_names: HashMap<SchemaId, &'a str>,
    column_names: HashMap<ColumnId, &'a str>,
    rel_by_constraint: HashMap<ConstraintId, &'a Relationship>,
    rel_by_fk_single: HashMap<SingleFkKey, &'a Relationship>,
    rel_by_fk_multi: HashMap<MultiFkKey, &'a Relationship>,
    emitted_relationships: HashSet<RelationshipId>,
}

impl<'a> Emitter<'a> {
    fn diagnose(
        &mut self,
        severity: DiagnosticSeverity,
        code: &'static str,
        message: impl Into<String>,
    ) {
        self.diagnostics
            .push(DbmlDiagnostic::new(severity, code, message, 0, 0));
    }

    fn column_name(&self, id: ColumnId) -> Option<&'a str> {
        self.column_names.get(&id).copied()
    }

    fn schema_name_of(&self, entity: &Entity) -> &'a str {
        self.schema_names.get(&entity.schema).copied().unwrap_or("")
    }

    fn emit_project(&mut self) {
        let dialect = match self.diagram.dialect {
            Dialect::SqlServer => "mssql",
            Dialect::Postgres => "postgres",
            Dialect::MySql => "mysql",
            Dialect::MariaDb => "mariadb",
            Dialect::Sqlite => "sqlite",
            Dialect::CockroachDb => "cockroachdb",
            Dialect::ClickHouse => "clickhouse",
        };
        self.out.push_str("Project ");
        write_ident(&mut self.out, &self.diagram.name);
        self.out.push_str(" {\n  database_type: '");
        self.out.push_str(dialect);
        self.out.push_str("'\n");

        if let Some(entries) = self.diagram.extensions.entries(DBML_EXTENSION_NAMESPACE) {
            let mut extra: Vec<(&str, &str)> = entries
                .filter_map(|(key, val)| {
                    let suffix = key.strip_prefix("project.")?;
                    let text = val.as_str()?;
                    Some((suffix, text))
                })
                .collect();
            extra.sort_by_key(|(k, _)| *k);
            for (key, value) in extra {
                self.out.push_str("  ");
                self.out.push_str(key);
                self.out.push_str(": '");
                write_escaped_single_quote(&mut self.out, value);
                self.out.push_str("'\n");
            }
        }
        self.out.push_str("}\n\n");
    }

    fn emit_enums(&mut self) {
        let mut enums: Vec<&CustomType> = self.diagram.custom_types.values().collect();
        enums.sort_by(|a, b| {
            let sa = a
                .schema
                .and_then(|id| self.schema_names.get(&id).copied())
                .unwrap_or("");
            let sb = b
                .schema
                .and_then(|id| self.schema_names.get(&id).copied())
                .unwrap_or("");
            (sa, a.name.as_str()).cmp(&(sb, b.name.as_str()))
        });
        for ty in enums {
            if ty.kind != CustomTypeKind::Enum {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "dbml_unsupported_construct",
                    format!(
                        "user-defined type `{}` is not an enum and has no DBML representation; dropped with this diagnostic",
                        ty.name
                    ),
                );
                continue;
            }
            let Some(values) = parse_enum_values(ty) else {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "dbml_unsupported_construct",
                    format!(
                        "enum `{}` has a definition this codec did not write; it cannot be re-emitted as DBML",
                        ty.name
                    ),
                );
                continue;
            };
            let schema = ty
                .schema
                .and_then(|id| self.schema_names.get(&id).copied())
                .unwrap_or("");
            self.out.push_str("Enum ");
            write_qualified(&mut self.out, schema, &ty.name);
            self.out.push_str(" {\n");
            for value in values {
                self.out.push_str("  ");
                write_ident(&mut self.out, &value);
                self.out.push('\n');
            }
            self.out.push_str("}\n\n");
        }
    }

    fn emit_tables(&mut self) {
        let mut tables: Vec<&Entity> = self.diagram.entities.values().collect();
        tables.sort_by(|a, b| {
            let sa = self.schema_name_of(a);
            let sb = self.schema_name_of(b);
            (sa, a.name.as_str()).cmp(&(sb, b.name.as_str()))
        });
        for entity in tables {
            if entity.kind != EntityKind::Table {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "dbml_unsupported_construct",
                    format!(
                        "{} `{}` has no DBML representation; dropped with this diagnostic",
                        match entity.kind {
                            EntityKind::View => "view",
                            EntityKind::MaterializedView => "materialized view",
                            EntityKind::Table => unreachable!("filtered above"),
                            EntityKind::ExternalPlaceholder => "external placeholder",
                        },
                        entity.name
                    ),
                );
                continue;
            }
            self.emit_table(entity);
        }
    }

    fn emit_table(&mut self, entity: &'a Entity) {
        // Single O(K) pass over `entity.constraints` to collect CHECK
        // diagnostics, single-column PK/UNIQUE sets, inline single-column FKs,
        // and composite PK/UNIQUE constraints.
        let mut single_pk_cols: HashSet<ColumnId> = HashSet::new();
        let mut single_uq_cols: HashSet<ColumnId> = HashSet::new();
        let mut inline_fks_by_col: HashMap<ColumnId, Vec<&'a Constraint>> = HashMap::new();
        let mut composite_pks: Vec<&'a Constraint> = Vec::new();
        let mut composite_uniques: Vec<&'a Constraint> = Vec::new();

        for constraint in entity.constraints.values() {
            match &constraint.kind {
                ConstraintKind::Check => {
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "dbml_unsupported_construct",
                        format!(
                            "check constraint on `{}` has no DBML representation; dropped with this diagnostic",
                            entity.name
                        ),
                    );
                }
                ConstraintKind::PrimaryKey => {
                    if constraint.columns.len() == 1 {
                        single_pk_cols.insert(constraint.columns[0]);
                    } else if constraint.columns.len() >= 2 {
                        composite_pks.push(constraint);
                    }
                }
                ConstraintKind::Unique => {
                    if constraint.columns.len() == 1 {
                        single_uq_cols.insert(constraint.columns[0]);
                    } else if constraint.columns.len() >= 2 {
                        composite_uniques.push(constraint);
                    }
                }
                ConstraintKind::ForeignKey { .. } => {
                    if constraint.columns.len() == 1 && constraint.name.is_none() {
                        inline_fks_by_col
                            .entry(constraint.columns[0])
                            .or_default()
                            .push(constraint);
                    }
                }
            }
        }

        let schema = self.schema_name_of(entity);
        let alias = self
            .diagram
            .extensions
            .entries(DBML_EXTENSION_NAMESPACE)
            .and_then(|_| {
                self.diagram
                    .extensions
                    .get(DBML_EXTENSION_NAMESPACE, &format!("alias.{}", entity.id))
            })
            .and_then(|v| v.as_str());

        self.out.push_str("Table ");
        write_qualified(&mut self.out, schema, &entity.name);
        if let Some(alias) = alias {
            self.out.push_str(" as ");
            write_ident(&mut self.out, alias);
        }
        self.out.push_str(" {\n");

        for &col_id in &entity.columns {
            if let Some(column) = entity.column_data.get(&col_id) {
                let is_pk = single_pk_cols.contains(&col_id);
                let is_unique = single_uq_cols.contains(&col_id);
                let inline_fks = inline_fks_by_col
                    .get(&col_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                self.emit_field(entity, column, is_pk, is_unique, inline_fks);
            }
        }

        self.emit_index_block(entity, composite_pks, composite_uniques);

        if let Some(comment) = &entity.comment {
            self.out.push_str("  Note: '");
            write_escaped_single_quote(&mut self.out, comment);
            self.out.push_str("'\n");
        }
        self.out.push_str("}\n\n");
    }

    fn emit_index_block(
        &mut self,
        entity: &'a Entity,
        mut composite_pks: Vec<&'a Constraint>,
        mut composite_uniques: Vec<&'a Constraint>,
    ) {
        if composite_pks.is_empty() && composite_uniques.is_empty() && entity.indexes.is_empty() {
            return;
        }

        composite_pks.sort_by(|a, b| {
            (a.name.as_deref().unwrap_or(""), a.id).cmp(&(b.name.as_deref().unwrap_or(""), b.id))
        });
        composite_uniques.sort_by(|a, b| {
            (a.name.as_deref().unwrap_or(""), a.id).cmp(&(b.name.as_deref().unwrap_or(""), b.id))
        });
        let mut indexes: Vec<&sqlly_diagram_model::Index> = entity.indexes.values().collect();
        indexes.sort_by(|a, b| a.name.cmp(&b.name));

        self.out.push_str("  indexes {\n");
        for pk in composite_pks {
            self.out.push_str("    (");
            self.write_column_id_list(&pk.columns);
            self.out.push_str(") [pk");
            if let Some(name) = &pk.name {
                self.out.push_str(", name: '");
                write_escaped_single_quote(&mut self.out, name);
                self.out.push('\'');
            }
            self.out.push_str("]\n");
        }
        for uq in composite_uniques {
            self.out.push_str("    (");
            self.write_column_id_list(&uq.columns);
            self.out.push_str(") [");
            if let Some(name) = &uq.name {
                self.out.push_str("name: '");
                write_escaped_single_quote(&mut self.out, name);
                self.out.push_str("', ");
            }
            self.out.push_str("unique]\n");
        }
        for index in indexes {
            if index.keys.iter().any(|k| k.direction.is_some()) {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "dbml_dropped_property",
                    format!(
                        "index `{}` carries per-key sort directions, which DBML cannot express; emitted without them",
                        index.name
                    ),
                );
            }
            self.out.push_str("    (");
            for (idx, k) in index.keys.iter().enumerate() {
                if idx > 0 {
                    self.out.push_str(", ");
                }
                match (&k.column, &k.expression) {
                    (Some(id), _) => {
                        let name = self.column_name(*id).unwrap_or("__dangling__");
                        write_ident(&mut self.out, name);
                    }
                    (None, Some(expr)) => {
                        self.out.push('`');
                        write_escaped_backtick(&mut self.out, expr);
                        self.out.push('`');
                    }
                    (None, None) => {
                        write_ident(&mut self.out, "__dangling__");
                    }
                }
            }
            self.out.push_str(") [name: '");
            write_escaped_single_quote(&mut self.out, &index.name);
            self.out.push('\'');
            if index.unique {
                self.out.push_str(", unique");
            }
            if let Some(method) = &index.method {
                self.out.push_str(", type: ");
                self.out.push_str(method);
            }
            self.out.push_str("]\n");
        }
        self.out.push_str("  }\n");
    }

    fn find_matching_relationship(
        &self,
        source_entity: EntityId,
        target_entity: EntityId,
        source_cols: &[ColumnId],
        target_cols: &[ColumnId],
        constraint_id: ConstraintId,
    ) -> Option<&'a Relationship> {
        let by_cid = self.rel_by_constraint.get(&constraint_id).copied();
        let by_struct = if source_cols.len() == 1 && target_cols.len() == 1 {
            self.rel_by_fk_single
                .get(&(source_entity, target_entity, source_cols[0], target_cols[0]))
                .copied()
        } else if source_cols.len() == target_cols.len() {
            let pairs: Vec<(ColumnId, ColumnId)> = source_cols
                .iter()
                .copied()
                .zip(target_cols.iter().copied())
                .collect();
            self.rel_by_fk_multi
                .get(&(source_entity, target_entity, pairs))
                .copied()
        } else {
            None
        };
        match (by_cid, by_struct) {
            (Some(a), Some(b)) => Some(if a.id <= b.id { a } else { b }),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn emit_field(
        &mut self,
        entity: &Entity,
        column: &sqlly_diagram_model::Column,
        is_pk: bool,
        is_unique: bool,
        inline_fks: &[&Constraint],
    ) {
        self.out.push_str("  ");
        write_ident(&mut self.out, &column.name);
        self.out.push(' ');

        if !column.raw_type.is_empty() && column.raw_type.contains('(') {
            self.out.push_str(&column.raw_type);
        } else {
            match (column.length, column.precision, column.scale) {
                (Some(n), _, _) => {
                    let _ = write!(self.out, "{}({n})", column.normalized_type);
                }
                (_, Some(p), Some(s)) => {
                    let _ = write!(self.out, "{}({p},{s})", column.normalized_type);
                }
                _ if !column.raw_type.is_empty() => {
                    self.out.push_str(&column.raw_type);
                }
                _ => {
                    self.out.push_str(&column.normalized_type);
                }
            }
        }

        let mut any_setting = false;
        let open_or_sep = |out: &mut String, any: &mut bool| {
            if *any {
                out.push_str(", ");
            } else {
                out.push_str(" [");
                *any = true;
            }
        };

        if is_pk {
            open_or_sep(&mut self.out, &mut any_setting);
            self.out.push_str("pk");
        }
        if !column.nullable {
            open_or_sep(&mut self.out, &mut any_setting);
            self.out.push_str("not null");
        }
        if is_unique {
            open_or_sep(&mut self.out, &mut any_setting);
            self.out.push_str("unique");
        }
        if column.generation == Some(GenerationKind::Identity) {
            open_or_sep(&mut self.out, &mut any_setting);
            self.out.push_str("increment");
        } else if column.generation.is_some() {
            self.diagnose(
                DiagnosticSeverity::Warning,
                "dbml_unsupported_construct",
                format!(
                    "computed column `{}` has no DBML representation; emitted without its generation expression",
                    column.name
                ),
            );
        }
        if let Some(default) = &column.default {
            open_or_sep(&mut self.out, &mut any_setting);
            self.out.push_str("default: ");
            match default {
                DefaultExpr::Literal(text) => self.out.push_str(text),
                DefaultExpr::Expression(text) => {
                    self.out.push('`');
                    write_escaped_backtick(&mut self.out, text);
                    self.out.push('`');
                }
            }
        }
        if let Some(comment) = &column.comment {
            open_or_sep(&mut self.out, &mut any_setting);
            self.out.push_str("note: '");
            write_escaped_single_quote(&mut self.out, comment);
            self.out.push('\'');
        }

        for &constraint in inline_fks {
            if let ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                on_delete,
                on_update,
            } = &constraint.kind
            {
                let matching = self.find_matching_relationship(
                    entity.id,
                    *ref_entity,
                    &constraint.columns,
                    ref_columns,
                    constraint.id,
                );
                let cardinality = matching
                    .map(|r| r.cardinality)
                    .unwrap_or(Cardinality::ManyToOne);
                if let Some(rel) = matching {
                    self.emitted_relationships.insert(rel.id);
                }
                if let Some(target) = self.diagram.entity(*ref_entity)
                    && let Some(target_col) = ref_columns
                        .first()
                        .copied()
                        .and_then(|id| self.column_name(id))
                {
                    let target_schema = self.schema_name_of(target);
                    let op = cardinality_dbml_op(cardinality);
                    open_or_sep(&mut self.out, &mut any_setting);
                    self.out.push_str("ref: ");
                    self.out.push_str(op);
                    self.out.push(' ');
                    write_qualified(&mut self.out, target_schema, &target.name);
                    self.out.push('.');
                    write_ident(&mut self.out, target_col);
                    write_ref_actions(&mut self.out, *on_delete, *on_update);
                }
            }
        }

        if any_setting {
            self.out.push(']');
        }
        self.out.push('\n');
    }

    /// Standalone `Ref` statements: composite/named FK constraints plus any
    /// remaining `diagram.relationships` (`OneToOne`, `ManyToMany`, `Logical`,
    /// `Dependency`).
    fn emit_refs(&mut self) {
        let mut wrote_any = false;

        let mut refs: Vec<(&Entity, &Constraint)> = self
            .diagram
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Table)
            .flat_map(|e| e.constraints.values().map(move |c| (e, c)))
            .filter(|(_, c)| matches!(c.kind, ConstraintKind::ForeignKey { .. }))
            .filter(|(_, c)| c.columns.len() >= 2 || c.name.is_some())
            .collect();
        refs.sort_by(|a, b| {
            let sa = self.schema_name_of(a.0);
            let sb = self.schema_name_of(b.0);
            (
                sa,
                a.0.name.as_str(),
                a.1.name.as_deref().unwrap_or(""),
                a.1.id,
            )
                .cmp(&(
                    sb,
                    b.0.name.as_str(),
                    b.1.name.as_deref().unwrap_or(""),
                    b.1.id,
                ))
        });
        for &(entity, constraint) in &refs {
            let ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                on_delete,
                on_update,
            } = &constraint.kind
            else {
                continue;
            };
            let Some(target) = self.diagram.entity(*ref_entity) else {
                continue;
            };
            let matching = self.find_matching_relationship(
                entity.id,
                *ref_entity,
                &constraint.columns,
                ref_columns,
                constraint.id,
            );
            let cardinality = matching
                .map(|r| r.cardinality)
                .unwrap_or(Cardinality::ManyToOne);
            if let Some(rel) = matching {
                self.emitted_relationships.insert(rel.id);
            }
            let schema = self.schema_name_of(entity);
            let target_schema = self.schema_name_of(target);
            let op = cardinality_dbml_op(cardinality);
            if let Some(name) = &constraint.name {
                self.out.push_str("Ref ");
                write_ident(&mut self.out, name);
                self.out.push_str(": ");
            } else {
                self.out.push_str("Ref: ");
            }
            write_qualified(&mut self.out, schema, &entity.name);
            self.out.push_str(".(");
            self.write_column_id_list(&constraint.columns);
            self.out.push_str(") ");
            self.out.push_str(op);
            self.out.push(' ');
            write_qualified(&mut self.out, target_schema, &target.name);
            self.out.push_str(".(");
            self.write_column_id_list(ref_columns);
            self.out.push(')');
            write_ref_actions(&mut self.out, *on_delete, *on_update);
            self.out.push('\n');
            wrote_any = true;
        }

        // Emit remaining relationships not already covered by an emitted FK
        // constraint (ManyToMany `<>`, Logical, Dependency, or constraint-less FKs).
        let mut extra_rels: Vec<&Relationship> = self
            .diagram
            .relationships
            .values()
            .filter(|r| !self.emitted_relationships.contains(&r.id))
            .collect();
        extra_rels.sort_by_key(|r| {
            let s = self
                .diagram
                .entity(r.source_entity)
                .map(|e| (self.schema_name_of(e), e.name.as_str()))
                .unwrap_or(("", ""));
            let t = self
                .diagram
                .entity(r.target_entity)
                .map(|e| (self.schema_name_of(e), e.name.as_str()))
                .unwrap_or(("", ""));
            (s, t, r.constraint_name.as_deref().unwrap_or(""), r.id)
        });

        for rel in extra_rels {
            let (Some(source), Some(target)) = (
                self.diagram.entity(rel.source_entity),
                self.diagram.entity(rel.target_entity),
            ) else {
                continue;
            };
            let src_schema = self.schema_name_of(source);
            let tgt_schema = self.schema_name_of(target);

            match rel.kind {
                RelationshipKind::Dependency => {
                    self.out.push_str("// dependency: ");
                    write_qualified(&mut self.out, src_schema, &source.name);
                    self.out.push_str(" -> ");
                    write_qualified(&mut self.out, tgt_schema, &target.name);
                    self.out.push('\n');
                    self.diagnose(
                        DiagnosticSeverity::Warning,
                        "dbml_unsupported_construct",
                        format!(
                            "dependency edge `{}` -> `{}` has no native DBML syntax; emitted as a comment",
                            source.name, target.name
                        ),
                    );
                    wrote_any = true;
                }
                RelationshipKind::Logical | RelationshipKind::ForeignKey => {
                    if source.kind != EntityKind::Table
                        || target.kind != EntityKind::Table
                        || rel.column_pairs.is_empty()
                    {
                        self.out.push_str(if rel.kind == RelationshipKind::Logical {
                            "// logical relationship: "
                        } else {
                            "// foreign key relationship: "
                        });
                        write_qualified(&mut self.out, src_schema, &source.name);
                        self.out.push_str(" -> ");
                        write_qualified(&mut self.out, tgt_schema, &target.name);
                        self.out.push('\n');
                        self.diagnose(
                            DiagnosticSeverity::Warning,
                            "dbml_unsupported_construct",
                            format!(
                                "relationship `{}` -> `{}` has no table column pairs representable as DBML Ref; emitted as a comment",
                                source.name, target.name
                            ),
                        );
                        wrote_any = true;
                        continue;
                    }
                    if rel.kind == RelationshipKind::Logical
                        && rel.cardinality != Cardinality::ManyToMany
                    {
                        self.out.push_str("// logical relationship\n");
                    }
                    let op = cardinality_dbml_op(rel.cardinality);
                    if let Some(name) = &rel.constraint_name {
                        self.out.push_str("Ref ");
                        write_ident(&mut self.out, name);
                        self.out.push_str(": ");
                    } else {
                        self.out.push_str("Ref: ");
                    }
                    write_qualified(&mut self.out, src_schema, &source.name);
                    self.out.push_str(".(");
                    for (idx, &(s, _)) in rel.column_pairs.iter().enumerate() {
                        if idx > 0 {
                            self.out.push_str(", ");
                        }
                        let name = self.column_name(s).unwrap_or("__dangling__");
                        write_ident(&mut self.out, name);
                    }
                    self.out.push_str(") ");
                    self.out.push_str(op);
                    self.out.push(' ');
                    write_qualified(&mut self.out, tgt_schema, &target.name);
                    self.out.push_str(".(");
                    for (idx, &(_, t)) in rel.column_pairs.iter().enumerate() {
                        if idx > 0 {
                            self.out.push_str(", ");
                        }
                        let name = self.column_name(t).unwrap_or("__dangling__");
                        write_ident(&mut self.out, name);
                    }
                    self.out.push(')');
                    write_ref_actions(&mut self.out, rel.on_delete, rel.on_update);
                    self.out.push('\n');
                    wrote_any = true;
                }
            }
        }

        if wrote_any {
            self.out.push('\n');
        }
    }

    fn write_column_id_list(&mut self, columns: &[ColumnId]) {
        for (idx, &id) in columns.iter().enumerate() {
            if idx > 0 {
                self.out.push_str(", ");
            }
            let name = self.column_name(id).unwrap_or("__dangling__");
            write_ident(&mut self.out, name);
        }
    }

    fn emit_groups(&mut self) {
        let mut areas: Vec<&sqlly_diagram_model::Area> = self.diagram.areas.values().collect();
        areas.sort_by(|a, b| a.name.cmp(&b.name));
        for area in areas {
            self.out.push_str("TableGroup ");
            write_ident(&mut self.out, &area.name);
            if area.color != sqlly_diagram_model::Rgba8::NEUTRAL {
                let _ = write!(self.out, " [color: {}]", area.color.to_hex());
            }
            self.out.push_str(" {\n");
            for member in &area.members {
                if let Some(entity) = self.diagram.entity(*member) {
                    let schema = self.schema_name_of(entity);
                    self.out.push_str("  ");
                    write_qualified(&mut self.out, schema, &entity.name);
                    self.out.push('\n');
                }
            }
            self.out.push_str("}\n\n");
            if area.collapsed {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "dbml_dropped_property",
                    format!(
                        "collapse state of area `{}` is not representable in DBML; dropped with this diagnostic",
                        area.name
                    ),
                );
            }
        }
    }

    fn emit_notes(&mut self) {
        let mut notes: Vec<&sqlly_diagram_model::Note> = self.diagram.notes.values().collect();
        notes.sort_by(|a, b| a.text.cmp(&b.text));
        for note in &notes {
            if let Some(anchor) = &note.anchor {
                self.diagnose(
                    DiagnosticSeverity::Warning,
                    "dbml_dropped_property",
                    format!(
                        "note anchored to {} cannot be re-attached in DBML; emitted as a top-level note",
                        match anchor {
                            NoteAnchor::Entity(id) => format!(
                                "entity {}",
                                self.diagram
                                    .entity(*id)
                                    .map(|e| e.name.as_str())
                                    .unwrap_or("")
                            ),
                            NoteAnchor::Column(entity_id, _column_id) => format!(
                                "entity {}",
                                self.diagram
                                    .entity(*entity_id)
                                    .map(|e| e.name.as_str())
                                    .unwrap_or("")
                            ),
                        }
                    ),
                );
            }
            self.out.push_str("Note '");
            write_escaped_single_quote(&mut self.out, &note.text);
            self.out.push_str("'\n");
        }
        if !notes.is_empty() {
            self.out.push('\n');
        }
    }
}

#[inline]
fn write_ident(out: &mut String, name: &str) {
    out.push('"');
    if !name.as_bytes().contains(&b'"') {
        out.push_str(name);
    } else {
        for ch in name.chars() {
            if ch == '"' {
                out.push_str("\"\"");
            } else {
                out.push(ch);
            }
        }
    }
    out.push('"');
}

#[inline]
fn write_qualified(out: &mut String, schema: &str, name: &str) {
    if !schema.is_empty() {
        write_ident(out, schema);
        out.push('.');
    }
    write_ident(out, name);
}

#[inline]
fn write_escaped_single_quote(out: &mut String, text: &str) {
    if !text.as_bytes().contains(&b'\'') {
        out.push_str(text);
    } else {
        for ch in text.chars() {
            if ch == '\'' {
                out.push_str("''");
            } else {
                out.push(ch);
            }
        }
    }
}

#[inline]
fn write_escaped_backtick(out: &mut String, text: &str) {
    if !text.as_bytes().contains(&b'`') {
        out.push_str(text);
    } else {
        for ch in text.chars() {
            if ch == '`' {
                out.push_str("``");
            } else {
                out.push(ch);
            }
        }
    }
}

#[inline]
fn write_ref_actions(
    out: &mut String,
    on_delete: Option<ReferentialAction>,
    on_update: Option<ReferentialAction>,
) {
    match (on_delete, on_update) {
        (Some(d), Some(u)) => {
            out.push_str(" [delete: ");
            out.push_str(action_dbml(d));
            out.push_str(", update: ");
            out.push_str(action_dbml(u));
            out.push(']');
        }
        (Some(d), None) => {
            out.push_str(" [delete: ");
            out.push_str(action_dbml(d));
            out.push(']');
        }
        (None, Some(u)) => {
            out.push_str(" [update: ");
            out.push_str(action_dbml(u));
            out.push(']');
        }
        (None, None) => {}
    }
}

/// Extracts enum values from the `AS ENUM ('a', 'b')` definition shape this
/// codec writes.
fn parse_enum_values(ty: &CustomType) -> Option<Vec<String>> {
    let definition = ty.definition.as_deref()?;
    let rest = definition.trim().strip_prefix("AS ENUM (")?;
    let inner = rest.strip_suffix(')')?;
    let mut values = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_quote => in_quote = true,
            '\'' if in_quote => {
                if chars.peek() == Some(&'\'') {
                    current.push('\'');
                    chars.next();
                } else {
                    in_quote = false;
                    values.push(std::mem::take(&mut current));
                }
            }
            _ if in_quote => current.push(c),
            _ => {}
        }
    }
    Some(values)
}

fn cardinality_dbml_op(cardinality: Cardinality) -> &'static str {
    match cardinality {
        Cardinality::OneToOne => "-",
        Cardinality::OneToMany => "<",
        Cardinality::ManyToOne => ">",
        Cardinality::ManyToMany => "<>",
    }
}

fn action_dbml(action: ReferentialAction) -> &'static str {
    match action {
        ReferentialAction::Cascade => "cascade",
        ReferentialAction::Restrict => "restrict",
        ReferentialAction::NoAction => "no action",
        ReferentialAction::SetNull => "set null",
        ReferentialAction::SetDefault => "set default",
    }
}
